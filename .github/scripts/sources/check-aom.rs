#[path = "../../../crates/starfold-aom-sys/patch.rs"]
pub mod patch;

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().collect();
    let diff = std::fs::read_to_string(&args[2]).map_err(|e| e.to_string())?;
    patch::apply(std::path::Path::new(&args[1]), &diff)
}
