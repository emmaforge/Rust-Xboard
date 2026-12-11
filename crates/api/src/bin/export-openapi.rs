use std::io::{self, Write};

fn main() -> anyhow::Result<()> {
    let spec = xboard_api::build_openapi_3_0_json();
    let json = serde_json::to_string_pretty(&spec)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(json.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}
