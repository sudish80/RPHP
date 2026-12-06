<?php
header('Content-Type: application/json');
if (isset($_COOKIE['t'])) {
    setcookie('tc', $_COOKIE['t'], 0, '/');
}
$input = file_get_contents('php://input');
echo json_encode([
    'method' => $_SERVER['REQUEST_METHOD'] ?? null,
    'get' => $_GET,
    'post' => $_POST,
    'cookies' => $_COOKIE,
    'input_len' => strlen($input),
    'input_md5' => md5($input),
    'http_x_test' => $_SERVER['HTTP_X_TEST'] ?? null,
    'script_name' => $_SERVER['SCRIPT_NAME'] ?? null,
    'request_uri' => $_SERVER['REQUEST_URI'] ?? null,
    'remote_addr' => $_SERVER['REMOTE_ADDR'] ?? null,
]);
