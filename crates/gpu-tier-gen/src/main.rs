//! Regenerate the stealth crate's GPU capability tier tables from the
//! committed probe captures.

use gpu_tier_gen::{committed_tiers, emit_rust, rustfmt};

const OUT: &str = "crates/zendriver-stealth/src/gpu/tiers.rs";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tiers = committed_tiers();
    eprintln!("emitting {} tiers to {OUT}", tiers.len());
    std::fs::write(OUT, rustfmt(&emit_rust(&tiers))?)?;
    Ok(())
}
