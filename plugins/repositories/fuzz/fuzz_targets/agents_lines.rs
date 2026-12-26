#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    crabitty_plugin_repositories::scan::fuzzing::agents_lines(data);
});
