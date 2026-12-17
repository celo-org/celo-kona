//! `celo-reth` makes upstream's minimal pruning preset, which `download` uses without `--with-*`
//! flags, keep all block bodies. Checked through the binary, since `main` installs it.

use serde_json::{Value, json};
use std::process::Command;

/// A Celo Sepolia manifest at block 2,999,999 with six 500,000-block chunks per static file
/// segment.
fn manifest() -> Value {
    let file = |path: String| json!([{ "path": path, "size": 1, "blake3": "00" }]);
    let chunked = |name: &str| {
        let outputs: Vec<_> = (0..6).map(|i| file(format!("static_files/{name}_{i}"))).collect();
        json!({
            "blocks_per_file": 500_000,
            "total_blocks": 3_000_000,
            "chunk_sizes": vec![1; 6],
            "chunk_output_files": outputs,
        })
    };
    json!({
        "block": 2_999_999,
        "chain_id": 11_142_220,
        "storage_version": 2,
        "timestamp": 0,
        "base_url": "https://example.invalid/",
        "components": {
            "state": { "file": "state.tar.zst", "size": 1, "output_files": file("db/mdbx.dat".into()) },
            "headers": chunked("headers"),
            "transactions": chunked("transactions"),
        },
    })
}

/// `download --print-plan-json` with `preset`.
fn plan(preset: &str) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("manifest.json");
    std::fs::write(&manifest_path, manifest().to_string()).unwrap();
    Command::new(env!("CARGO_BIN_EXE_celo-reth"))
        .args(["download", "--chain", "celo-sepolia", "--print-plan-json", preset])
        .arg("--datadir")
        .arg(dir.path().join("datadir"))
        .arg("--manifest-path")
        .arg(&manifest_path)
        .output()
        .unwrap()
}

/// Transaction archives `download --print-plan-json` plans with `preset`.
fn planned_transaction_archives(preset: &str) -> usize {
    let output = plan(preset);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    // The plan follows the log lines.
    let stdout = String::from_utf8(output.stdout).unwrap();
    let start = if stdout.starts_with('{') { 0 } else { stdout.find("\n{").unwrap() + 1 };
    let plan: Value = serde_json::from_str(&stdout[start..]).unwrap();
    plan["archives"].as_array().unwrap().iter().filter(|a| a["component"] == "transactions").count()
}

#[test]
fn default_download_keeps_all_bodies() {
    // Upstream's minimal preset needs only the last chunk.
    assert_eq!(planned_transaction_archives("-y"), 6);
    assert_eq!(planned_transaction_archives("--full"), 6);
    let minimal = plan("--minimal");
    assert!(String::from_utf8_lossy(&minimal.stderr).contains("--minimal is not supported"));
}
