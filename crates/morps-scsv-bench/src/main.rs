//! **`morps-scsv-bench`**: Shielded CSV's workloads
//! ([`morps_scsv_bench::WORKLOADS`]) under `morps-bench`'s harness.
//!
//! ```text
//! cargo run --release -p morps-scsv-bench -- scsv-turn scsv-s2-turn --threads 1,4
//! ```

fn main() -> std::process::ExitCode {
    morps_bench::main(&morps_scsv_bench::WORKLOADS)
}
