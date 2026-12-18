use keylease_indexer::{parse_event, LeaseLedger, RawRpcEvent};
use std::fs;
use std::path::PathBuf;

fn print_usage() {
    eprintln!(
        r#"KeyLease Event Indexer

USAGE:
    keylease-indexer [OPTIONS]

OPTIONS:
    --rpc-url <URL>           Soroban RPC URL [default: https://soroban-testnet.stellar.org]
    --contract-id <ID>        KeyLeaseRegistry contract ID on Stellar
    --start-ledger <N>        Starting ledger sequence number (overrides saved cursor)
    --ledger-file <PATH>      File path to persist the lease ledger [default: lease_ledger.json]
    --fixture <FILE>          Read events from a local JSON fixture file (offline mode)
    --reset                   Ignore any existing checkpoint file and start from scratch
    --once                    Poll once and exit instead of continuous loop
    --poll-interval <SECS>    Interval in seconds between RPC polls [default: 5]
    -h, --help                Print this help information
"#
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut rpc_url = std::env::var("KEYLEASE_RPC_URL")
        .unwrap_or_else(|_| "https://soroban-testnet.stellar.org".to_string());
    let mut contract_id = std::env::var("KEYLEASE_CONTRACT_ID")
        .unwrap_or_else(|_| "CCEZYHUJUICXVPLH6UC2OFZL2RG23QQ7EMZOWE32WVQPT25DCTIAFH62".to_string());
    let mut ledger_file =
        std::env::var("KEYLEASE_LEDGER_PATH").unwrap_or_else(|_| "lease_ledger.json".to_string());
    let mut explicit_start_ledger: Option<u32> = None;
    let mut fixture_file: Option<PathBuf> = None;
    let mut reset_state = false;
    let mut once = false;
    let mut poll_interval_secs: u64 = 5;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" if i + 1 < args.len() => {
                rpc_url = args[i + 1].clone();
                i += 2;
            }
            "--contract-id" if i + 1 < args.len() => {
                contract_id = args[i + 1].clone();
                i += 2;
            }
            "--start-ledger" if i + 1 < args.len() => {
                let val: u32 = args[i + 1].parse().unwrap_or_else(|e| {
                    eprintln!("Invalid --start-ledger '{}': {e}", args[i + 1]);
                    std::process::exit(1);
                });
                explicit_start_ledger = Some(val);
                i += 2;
            }
            "--ledger-file" if i + 1 < args.len() => {
                ledger_file = args[i + 1].clone();
                i += 2;
            }
            "--fixture" if i + 1 < args.len() => {
                fixture_file = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--reset" => {
                reset_state = true;
                i += 1;
            }
            "--once" => {
                once = true;
                i += 1;
            }
            "--poll-interval" if i + 1 < args.len() => {
                poll_interval_secs = args[i + 1].parse().unwrap_or_else(|e| {
                    eprintln!("Invalid --poll-interval '{}': {e}", args[i + 1]);
                    std::process::exit(1);
                });
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }

    let mut ledger = if reset_state {
        println!("Resetting indexer state for {ledger_file}");
        LeaseLedger::new()
    } else {
        match LeaseLedger::load_or_create(&ledger_file) {
            Ok(loaded) => loaded,
            Err(e) => {
                eprintln!("Failed to load checkpoint: {e}");
                std::process::exit(1);
            }
        }
    };

    let start_ledger = ledger.resolve_start_ledger(explicit_start_ledger);

    if let Some(fixture) = fixture_file {
        println!("Reading events from fixture: {}", fixture.display());
        let content = fs::read_to_string(&fixture)?;
        let events: Vec<RawRpcEvent> = serde_json::from_str(&content)?;
        for event in events {
            let seq = event.ledger.unwrap_or(0);
            if let Some(parsed) = parse_event(&event) {
                ledger.apply_event(&parsed, seq);
            } else {
                ledger.advance_cursor(seq);
            }
        }
        ledger.save(&ledger_file)?;
        println!(
            "Indexed {} leases (last ledger: {}) into {}",
            ledger.leases.len(),
            ledger.last_indexed_ledger,
            ledger_file
        );
        return Ok(());
    }

    println!("Starting KeyLease event indexer (read-only mode, no secret keys required)");
    println!("RPC URL:      {rpc_url}");
    println!("Contract ID:  {contract_id}");
    if explicit_start_ledger.is_none() && ledger.last_indexed_ledger > 0 {
        println!(
            "Resume cursor: ledger {} (last indexed: {})",
            start_ledger, ledger.last_indexed_ledger
        );
    } else {
        println!("Start ledger: {start_ledger}");
    }
    println!("Ledger store: {ledger_file}");

    let mut current_ledger = start_ledger;

    loop {
        let request_payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getEvents",
            "params": {
                "startLedger": current_ledger,
                "filters": [
                    {
                        "type": "contract",
                        "contractIds": [contract_id]
                    }
                ],
                "limit": 100
            }
        });

        match ureq::post(&rpc_url).send_json(&request_payload) {
            Ok(response) => {
                let resp_val: serde_json::Value = response.into_json()?;
                if let Some(events_arr) = resp_val["result"]["events"].as_array() {
                    for ev in events_arr {
                        if let Ok(raw_ev) = serde_json::from_value::<RawRpcEvent>(ev.clone()) {
                            let seq = raw_ev.ledger.unwrap_or(current_ledger);
                            if let Some(parsed) = parse_event(&raw_ev) {
                                ledger.apply_event(&parsed, seq);
                            } else {
                                ledger.advance_cursor(seq);
                            }
                            if seq >= current_ledger {
                                current_ledger = seq + 1;
                            }
                        }
                    }
                }
                if let Some(latest) = resp_val["result"]["latestLedger"].as_u64() {
                    let latest = latest as u32;
                    ledger.advance_cursor(latest);
                    if current_ledger <= latest {
                        current_ledger = latest + 1;
                    }
                }
                ledger.save(&ledger_file)?;
            }
            Err(e) => {
                eprintln!("[WARN] RPC request failed: {e}; will retry");
            }
        }

        if once {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(poll_interval_secs));
    }

    Ok(())
}
