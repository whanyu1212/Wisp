use clap::Parser;
use wisp_tui::transcript_benchmark::{BenchmarkError, run_scaling};

#[derive(Parser)]
#[command(about = "Measure one headless Ratatui transcript in a fresh process")]
struct Arguments {
    /// Message count: 10000, 50000, 100000 or 200 for a smoke check.
    messages: usize,
}

fn main() -> Result<(), BenchmarkError> {
    let sample = run_scaling(Arguments::parse().messages)?;
    println!("messages first_ns redraw_ns up_ns down_ns resize_ns");
    println!("{sample}");
    Ok(())
}
