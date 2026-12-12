const COMMANDS: &[&str] = &[
    "send",
    "open_body",
    "write_body",
    "read_body",
    "cancel",
    "drop_body",
    "reset",
    "stats",
    "set_media_stream_base",
    "media_loopback",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS).build();
}
