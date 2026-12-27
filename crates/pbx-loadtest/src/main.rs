use pbx_loadtest::{generated_at_unix, parse_levels, run_load, LoadReport, Mode};

const USAGE: &str = "pbx-loadtest

Usage:
  pbx-loadtest [--calls 100,500,1000,5000] [--mode media|signaling] [--json-out <file>]

Defaults:
  --calls 100,500,1000,5000
  --mode media (SDP offer/answer + RTP relay bind per call)
";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut calls = "100,500,1000,5000".to_string();
    let mut mode = Mode::Media;
    let mut json_out = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(());
            }
            "--calls" => {
                index += 1;
                calls = args.get(index).cloned().ok_or("--calls requires a value")?;
            }
            "--mode" => {
                index += 1;
                let value = args.get(index).cloned().ok_or("--mode requires a value")?;
                mode = Mode::parse(&value).ok_or_else(|| format!("invalid mode: {value}"))?;
            }
            "--json-out" => {
                index += 1;
                json_out = Some(
                    args.get(index)
                        .cloned()
                        .ok_or("--json-out requires a path")?,
                );
            }
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}").into()),
        }
        index += 1;
    }
    let levels = parse_levels(&calls)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let report: LoadReport = runtime.block_on(async move { run_load(&levels, mode).await });
    let json = serde_json::to_string_pretty(&report)?;
    if let Some(path) = json_out {
        std::fs::write(&path, &json)?;
        eprintln!(
            "load test finished (mode={}, levels={:?}, at={}) -> {}",
            report.mode.as_str(),
            report
                .levels
                .iter()
                .map(|level| level.calls)
                .collect::<Vec<_>>(),
            generated_at_unix(),
            path
        );
    } else {
        println!("{json}");
    }
    Ok(())
}
