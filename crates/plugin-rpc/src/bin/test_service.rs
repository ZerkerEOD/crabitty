//! The test service binary (`test-service` feature); the body is
//! `hermitty_plugin_rpc::test_service`.

fn main() -> std::process::ExitCode {
    hermitty_plugin_rpc::test_service::main()
}
