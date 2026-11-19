//! The test service binary (`test-service` feature); the body is
//! `crabitty_plugin_rpc::test_service`.

fn main() -> std::process::ExitCode {
    crabitty_plugin_rpc::test_service::main()
}
