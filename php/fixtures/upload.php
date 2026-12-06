<?php
header('Content-Type: application/json');
$file = $_FILES['f'] ?? null;
echo json_encode([
    'file_name' => $file['name'] ?? null,
    'file_size' => $file['size'] ?? null,
    'file_content' => isset($file['tmp_name']) ? file_get_contents($file['tmp_name']) : null,
]);
