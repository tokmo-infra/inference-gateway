//! Offline migration and verification. Does not bind a listener or read production secrets.
use tokmo_gateway::config::{Rules, registry};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let action = args.next().ok_or("expected migrate|check")?;
    let raw = std::fs::read(args.next().ok_or("expected rules path")?)?;
    let bytes = match action.as_str() {
        "migrate" => serde_json::to_vec_pretty(&registry::migrate(serde_json::from_slice(&raw)?)?)?,
        "check" => raw,
        _ => return Err("expected migrate|check".into()),
    };
    let mut rules = Rules::from_document(&bytes)?;
    rules.install_media_limits()?;
    rules.validate()?;
    if action == "migrate" {
        use std::io::Write;
        std::io::stdout().write_all(&bytes)?;
    } else {
        println!("validated {} bindings", rules.backend_bindings.len())
    }
    Ok(())
}
