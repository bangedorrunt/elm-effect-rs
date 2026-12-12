//! The tear host binary: serves every model test in this crate.
//! Run with `tear test conformance/Cargo.toml` (see docs/parity/conformance.md).

mod durable_log;

fn main() {
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = vec![Box::new(durable_log::DurableLogTest)];
    if let Err(err) = tear_host::serve_tests(tests) {
        eprintln!("conformance-host: {err}");
        std::process::exit(1);
    }
}
