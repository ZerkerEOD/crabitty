//! libFuzzer entry point: the bytes a client sends, decoded and validated
//! as the server does (`hermitty_ipc::fuzz_server_input`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hermitty_ipc::fuzz_server_input(data);
});
