/*
 * rphp_shim.c — the minimal C bridge between Rust and the embedded PHP SAPI.
 *
 * Why this file exists:
 *  - `zend_try` / `zend_catch` run PHP code under a setjmp/longjmp barrier
 *    (EG(bailout)). longjmp unwinding *across Rust frames* is undefined
 *    behaviour, so the barrier must live in C. Rust supplies the work to run
 *    and the buffers to write into; C supplies the jump buffer that keeps a
 *    PHP fatal error from taking down the process.
 *  - `SG(...)`, `CG(...)`, `EG(...)` and the ZTS bootstrap are macro-heavy
 *    internals that are far safer to invoke from C.
 *
 * Everything else (capture buffers, error formatting, request lifecycle
 * orchestration) lives in Rust.
 *
 * Threading model: with --enable-zts every OS thread doing PHP work must have
 * its TSRM resource block (`rphp_thread_init`). The per-request state below
 * uses __thread storage so multiple worker threads can run requests
 * concurrently (Phase 3+).
 */

#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <pthread.h>
#include <dirent.h>

#include <sapi/embed/php_embed.h>
#include <main/php_variables.h>
#include <ext/standard/php_standard.h>
#include <Zend/zend_smart_str.h>

/* ------------------------------------------------------------------ types */

typedef int (*rphp_run_fn)(void *opaque);
typedef size_t (*rphp_ub_write_fn)(const char *, size_t);
typedef void (*rphp_log_message_fn)(const char *, int);
typedef void (*rphp_error_cb_fn)(int type, zend_string *error_filename,
	const uint32_t error_lineno, zend_string *message);

/* A request as handed in from Rust. All strings are NUL-terminated and valid
 * for the duration of the request execution. */
typedef struct {
	const char *method;
	const char *uri;
	const char *query_string;
	const char *cookie_data;
	const char *content_type;
	const char *remote_addr;
	const char *server_name;
	const char *host;
	const char *scheme;
	const char *proto;
	const char *document_root;
	const char *script_name;
	const char *path_translated;
	zend_long content_length;
	const unsigned char *post_body;
	size_t post_body_len;
	const unsigned char *extra_blob; /* length-prefixed pairs; may be NULL */
	size_t extra_blob_len;
	size_t extra_count;
} rphp_request_t;

/* ------------------------------------------------------- per-thread state */

static __thread rphp_request_t tls_req;
static __thread const char *tls_cookie;
static __thread const unsigned char *tls_post;
static __thread size_t tls_post_len;
static __thread size_t tls_post_off;

static __thread int tls_resp_status;
static __thread char *tls_resp_headers[512];
static __thread int tls_resp_nheaders;

/* ------------------------------------------------------------ bailout box */

/* Run `run` under a zend bailout barrier. Returns the runner's return value,
 * or -1 when a bailout (fatal error, or exit()) was caught and longjmp'd
 * back to us. */
int rphp_with_bailout(rphp_run_fn run, void *opaque)
{
	int rc;

	zend_try {
		rc = run(opaque);
	} zend_catch {
		rc = -1;
	} zend_end_try();

	return rc;
}

typedef struct {
	const char *path;
} rphp_file_ctx;

static int rphp_exec_impl(void *opaque)
{
	rphp_file_ctx *ctx = (rphp_file_ctx *)opaque;
	zend_file_handle fh;
	int rc;

	memset(&fh, 0, sizeof(fh));
	zend_stream_init_filename(&fh, ctx->path);

	rc = php_execute_script(&fh);

	/* Make sure captured headers are finalized even if the script produced no
	 * output (header-only responses). */
	if (!SG(headers_sent)) {
		sapi_send_headers();
	}

	return rc;
}

int rphp_exec_file(const char *path)
{
	rphp_file_ctx ctx;

	ctx.path = path;
	return rphp_with_bailout(rphp_exec_impl, &ctx);
}

/* ----------------------------------------------------- SAPI I/O callbacks */

static const char *rphp_read_cookies(void)
{
	return tls_cookie;
}

static size_t rphp_read_post(char *buffer, size_t count_bytes)
{
	size_t remaining = tls_post_len - tls_post_off;
	size_t n = remaining < count_bytes ? remaining : count_bytes;

	if (n > 0) {
		memcpy(buffer, tls_post + tls_post_off, n);
		tls_post_off += n;
	}
	return n;
}

/* Reflect a request into the $_SERVER table (CGI-style names). */
static void rphp_register_server_variables(zval *track_vars_array)
{
	zval zv;
	const unsigned char *q = tls_req.extra_blob;
	size_t i;

#define RPHP_SRV(k, v) do { \
		const char *_k = (k), *_v = (v); \
		if (_k && _v) { \
			ZVAL_STRING(&zv, _v); \
			zend_hash_str_update(Z_ARRVAL_P(track_vars_array), _k, strlen(_k), &zv); \
		} \
	} while (0)

	RPHP_SRV("REQUEST_METHOD", tls_req.method);
	RPHP_SRV("QUERY_STRING", tls_req.query_string);
	RPHP_SRV("REQUEST_URI", tls_req.uri);
	RPHP_SRV("SCRIPT_NAME", tls_req.script_name);
	RPHP_SRV("SCRIPT_FILENAME", tls_req.path_translated);
	RPHP_SRV("DOCUMENT_ROOT", tls_req.document_root);
	RPHP_SRV("CONTENT_TYPE", tls_req.content_type);
	RPHP_SRV("SERVER_NAME", tls_req.host);
	RPHP_SRV("HTTP_HOST", tls_req.host);
	RPHP_SRV("REMOTE_ADDR", tls_req.remote_addr);
	RPHP_SRV("HTTPS", tls_req.scheme ? (strcmp(tls_req.scheme, "https") == 0 ? "on" : "off") : NULL);
	RPHP_SRV("SERVER_PROTOCOL", tls_req.proto ? tls_req.proto : "HTTP/1.1");
	RPHP_SRV("GATEWAY_INTERFACE", "CGI/1.1");

	for (i = 0; i < tls_req.extra_count; i++) {
		uint32_t lk, lv;
		const char *k, *v;

		if ((size_t)(q - tls_req.extra_blob) + 4 > tls_req.extra_blob_len) {
			break;
		}
		memcpy(&lk, q, 4); q += 4;
		k = (const char *)q; q += lk;
		if ((size_t)(q - tls_req.extra_blob) + 4 > tls_req.extra_blob_len) {
			break;
		}
		memcpy(&lv, q, 4); q += 4;
		v = (const char *)q; q += lv;
		if ((size_t)(q - tls_req.extra_blob) > tls_req.extra_blob_len) {
			break;
		}
		ZVAL_STRINGL(&zv, v, lv);
		zend_hash_str_update(Z_ARRVAL_P(track_vars_array), k, lk, &zv);
	}

#undef RPHP_SRV
}

/* Collect the response headers into a per-thread buffer for Rust. Returns
 * SAPI_HEADER_SENT_SUCCESSFULLY so the engine does not re-send via the
 * send_header callback. */
static int rphp_send_headers(sapi_headers_struct *sapi_headers)
{
	sapi_header_struct *h;
	int code = sapi_headers->http_response_code;

	tls_resp_status = code > 0 ? code : 200;
	tls_resp_nheaders = 0;

	h = (sapi_header_struct *)zend_llist_get_first(&sapi_headers->headers);
	while (h) {
		if (tls_resp_nheaders >= (int)(sizeof(tls_resp_headers) / sizeof(tls_resp_headers[0]))) {
			break;
		}
		if (h->header && h->header_len > 0) {
			char *copy = malloc(h->header_len + 1);
			if (!copy) {
				break;
			}
			memcpy(copy, h->header, h->header_len);
			copy[h->header_len] = '\0';
			tls_resp_headers[tls_resp_nheaders++] = copy;
		}
		h = (sapi_header_struct *)zend_llist_get_next(&sapi_headers->headers);
	}

	return SAPI_HEADER_SENT_SUCCESSFULLY;
}

/* ------------------------------------------------------------- bootstrap */

static sapi_module_struct rphp_module;
static int rphp_running = 0;
static char rphp_ini_full[8192];

/* Forward declaration: RPHP_INI is defined below but read by
 * rphp_build_ini_with_ocache() before its definition point.
 */
static const char RPHP_INI[];

/* Locate opcache.so under the PHP extensions directory and, when found,
 * append its zend_extension= line to the INI policy so the embedded runtime
 * gets bytecode caching just like a production build.
 */
static void rphp_build_ini_with_ocache(void)
{
	const char *base = getenv("RPHP_PHP_PREFIX");
	size_t len = strlen(RPHP_INI);

	if (len >= sizeof(rphp_ini_full)) {
		return;
	}
	memcpy(rphp_ini_full, RPHP_INI, len + 1);

	if (!base || !*base) {
		return;
	}

	char exts[4096];
	snprintf(exts, sizeof(exts), "%s/lib/php/extensions", base);
	DIR *d = opendir(exts);
	if (!d) {
		return;
	}
	struct dirent *e;
	char found[4096] = {0};
	while ((e = readdir(d)) != NULL) {
		if (e->d_name[0] == '.') {
			continue;
		}
		char probe[8192];
		snprintf(probe, sizeof(probe), "%s/%s/opcache.so", exts, e->d_name);
		if (access(probe, R_OK) == 0) {
			snprintf(found, sizeof(found), "%s", probe);
			break;
		}
	}
	closedir(d);

	if (!found[0]) {
		return;
	}
	if (len + strlen(found) + 32 >= sizeof(rphp_ini_full)) {
		return;
	}
	snprintf(rphp_ini_full + len, sizeof(rphp_ini_full) - len,
		"zend_extension=%s\n", found);
}

/* The minimal INI policy for a server-side embed. We own all diagnostics via
 * zend_error_cb, so display/log_errors are off to prevent double output. */
static const char RPHP_INI[] =
	"html_errors=0\n"
	"register_argc_argv=1\n"
	"implicit_flush=1\n"
	"output_buffering=0\n"
	"max_execution_time=0\n"
	"max_input_time=-1\n"
	"display_errors=0\n"
	"log_errors=0\n"
	"error_reporting=32767\n"
	"date.timezone=UTC\n"
	"expose_php=0\n"
	"auto_globals_jit=0\n";

int rphp_bootstrap(rphp_ub_write_fn ub_write, rphp_log_message_fn log_message)
{
	if (rphp_running) {
		return 0;
	}

#if defined(ZTS)
	if (!php_tsrm_startup()) {
		return -1;
	}
#endif

	zend_signal_startup();

	/* Start from the embed SAPI's own module definition, then override the
	 * pieces we manage from Rust. */
	memcpy(&rphp_module, &php_embed_module, sizeof(rphp_module));
	rphp_module.name = "rphp";
	rphp_module.pretty_name = "rphp (embedded PHP)";
	rphp_build_ini_with_ocache();
	rphp_module.ini_entries = rphp_ini_full;
	rphp_module.additional_functions = NULL;
	if (ub_write) {
		rphp_module.ub_write = ub_write;
	}
	if (log_message) {
		rphp_module.log_message = log_message;
	}
	rphp_module.read_cookies = rphp_read_cookies;
	rphp_module.read_post = rphp_read_post;
rphp_module.register_server_variables = rphp_register_server_variables;
	rphp_module.send_headers = rphp_send_headers;

	sapi_startup(&rphp_module);
	if (rphp_module.startup(&rphp_module) == FAILURE) {
		return -1;
	}

	SG(options) |= SAPI_OPTION_NO_CHDIR;

	rphp_running = 1;
	return 0;
}

void rphp_shutdown(void)
{
	if (!rphp_running) {
		return;
	}

	php_module_shutdown();
	sapi_shutdown();
	rphp_running = 0;
}

/* --------------------------------------------------------------- requests */

/* Fill SG(request_info) from a rphp_request_t and start the request. Must be
 * called on a thread whose TSRM block exists (rphp_thread_init). */
static int rphp_request_begin_raw(const rphp_request_t *req)
{
	tls_req = *req;
	tls_cookie = req->cookie_data;
	tls_post = req->post_body;
	tls_post_len = req->post_body_len;
	tls_post_off = 0;
	tls_resp_status = 0;
	tls_resp_nheaders = 0;

	SG(server_context) = (void *)1; /* non-NULL: enable POST/cookie reading */
	SG(request_info).request_method = req->method;
	SG(request_info).request_uri = (char *)req->uri;
	SG(request_info).query_string = (char *)req->query_string;
	SG(request_info).content_type = req->content_type;
	SG(request_info).content_length = req->content_length;
	SG(request_info).proto_num = 1001; /* HTTP/1.1 */

	return php_request_startup();
}

static pthread_mutex_t ext_lock = PTHREAD_MUTEX_INITIALIZER;
static __thread int tls_ext_registered = 0;

int rphp_request_begin(const rphp_request_t *req)
{
	int rc;

	if (req) {
		rc = rphp_request_begin_raw(req);
	} else {
		/* No request descriptor: run with an empty environment (file-only
		 * execution, e.g. worker bootstrap or tests). */
		memset(&tls_req, 0, sizeof(tls_req));
		tls_cookie = NULL;
		tls_post = NULL;
		tls_post_len = 0;
		tls_post_off = 0;
		tls_resp_status = 0;
		tls_resp_nheaders = 0;

		SG(server_context) = (void *)1;
		SG(request_info).request_method = "GET";
		SG(request_info).request_uri = "/";
		SG(request_info).query_string = NULL;
		SG(request_info).content_type = NULL;
		SG(request_info).content_length = 0;
		SG(request_info).proto_num = 1001; /* HTTP/1.1 */

		rc = php_request_startup();
	}

	return rc;
}

/* Finish the request; exposes the captured status + headers for Rust. */
void rphp_request_end(int *status_out, char ***headers_out, int *nheaders_out)
{
	php_request_shutdown(NULL);

	if (status_out) {
		*status_out = tls_resp_status;
	}
	if (headers_out) {
		*headers_out = tls_resp_headers;
	}
	if (nheaders_out) {
		*nheaders_out = tls_resp_nheaders;
	}

	tls_resp_status = 0;
	tls_resp_nheaders = 0;
	SG(server_context) = NULL;
}

void rphp_free_response_headers(char **headers, int nheaders)
{
	int i;

	for (i = 0; i < nheaders; i++) {
		free(headers[i]);
	}
}

/* Ensure the calling thread has its ZTS resource block (TLS base) allocated.
 * Every OS thread that will touch PHP globals (CG/EG/SG) must run this once,
 * before any other PHP call; without it, the fast TLS macro path reads
 * uninitialized storage on threads created after bootstrap. */
void rphp_set_request_argv(int argc, char **argv)
{
	SG(request_info).argc = argc;
	SG(request_info).argv = argv;
}

int rphp_thread_init(void)
{
#if defined(ZTS)
	if (!ts_resource(0)) {
		return -1;
	}
#endif
	return 0;
}

/* ------------------------------------------------------------------ error */

/* Install the Rust callback as the engine's single error reporting point.
 * The engine calls `zend_error_cb` for every diagnostic (fatal or not), so
 * this one hook captures everything we need. */
void rphp_install_error_cb(rphp_error_cb_fn cb)
{
	zend_error_cb = cb;
}

