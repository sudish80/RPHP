<?php
/**
 * worker.php — worker-mode request loop (Phase 4).
 *
 * Boots once per worker and then serves many requests without re-booting.
 * The Rust pool runs this script with argv = [script, socket_path]; the
 * worker connects to the Unix socket and exchanges one JSON object per line
 * in each direction.
 *
 * Protocol:
 *   in:  {"method":..,"uri":..,"query_string":..,"cookies":..,
 *         "content_type":..,"remote_addr":..,"server_name":..,"host":..,
 *         "scheme":..,"proto":..,"document_root":..,"script_name":..,
 *         "path_translated":..,"body":[...],"extra_server_vars":{..}}
 *   out: {"status":200,"headers":{..},"body":".."}
 */

$GLOBALS['boots'] = 1;

$argv = isset($_SERVER['argv']) ? $_SERVER['argv'] : [];
$sockPath = isset($argv[1]) ? (string)$argv[1] : '';
if ($sockPath === '') {
    exit(1);
}

$sock = stream_socket_client('unix://' . $sockPath, $errno, $errstr, 10.0);
if (!$sock) {
    exit(2);
}
stream_set_blocking($sock, true);

fwrite($sock, "READY\n");
fflush($sock);

while (($line = fgets($sock)) !== false) {
    $line = trim($line);
    if ($line === '') {
        continue;
    }
    $req = json_decode($line, true);
    if (!is_array($req)) {
        continue;
    }

    $uri = isset($req['uri']) ? (string)$req['uri'] : '/';

    // Crash-isolation hook: a request containing "trigger_fatal" makes this
    // worker die mid-loop; the pool must respawn it.
    if (strpos($uri, 'trigger_fatal') !== false) {
        undefined_function_xyz();
    }

    $status = 200;
    $headers = [
        'Content-Type' => 'text/plain; charset=utf-8',
        'X-Rphp-Boots' => (string)$GLOBALS['boots'],
        'X-Rphp-Worker' => (string)getmypid(),
    ];
    $body = 'worker boots=' . $GLOBALS['boots'] . " uri=$uri\n";

    $payload = json_encode([
        'status' => $status,
        'headers' => $headers,
        'body' => $body,
    ]);
    fwrite($sock, $payload . "\n");
    fflush($sock);
}
