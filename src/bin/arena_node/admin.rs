//! Operator commands only. No configuration or SQL endpoints are exposed to players.
use serde_json::{json, Value};
use server::arena;
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    io::{self, Write},
    path::Path,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
fn ask(label: &str, current: &str) -> Result<String> {
    print!("{label} [{current}] > ");
    io::stdout().flush()?;
    let mut s = String::new();
    if io::stdin().read_line(&mut s)? == 0 {
        return Err("Cancelled".into());
    }
    Ok(if s.trim().is_empty() {
        current.to_owned()
    } else {
        s.trim().to_owned()
    })
}
fn csv(s: &str) -> Vec<&str> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty() && *x != "-")
        .collect()
}
fn configure(config: &mut Value, key: &str) -> Result<()> {
    let old = &config["games"][key];
    let program = ask(
        "Program version",
        old["program"].as_str().unwrap_or("nightshift-v1"),
    )?;
    let capacity = ask(
        "Room limit",
        &old["capacity"].as_u64().unwrap_or(64).to_string(),
    )?
    .parse::<usize>()?;
    let local = format!(
        "{}=local",
        config["node"].as_str().ok_or("Missing node ID")?
    );
    let nodes = old["nodes"]
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(n, u)| format!("{}={}", n, u.as_str().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or(local);
    let entries = ask("Node IDs and origins, comma-separated", &nodes)?;
    let nodes = csv(&entries)
        .into_iter()
        .map(|p| p.split_once('=').ok_or("Expected node=origin"))
        .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
    let drain = ask(
        "Nodes draining, comma-separated, '-' clears",
        &strings(&old["drain"], "-"),
    )?;
    let database = ask(
        "Database ID or '-' to disable",
        old["storage"]["database"].as_str().unwrap_or("-"),
    )?;
    let storage = if database == "-" {
        Value::Null
    } else {
        let names = ask(
            "Tables (matches,daily)",
            &strings(&old["storage"]["tables"], "matches,daily"),
        )?;
        json!({"database":database,"tables":csv(&names)})
    };
    let binding = json!({"program":program,"nodes":nodes,"capacity":capacity,"drain":csv(&drain),"storage":storage});
    println!("{}", serde_json::to_string_pretty(&binding)?);
    config["games"][key] = binding;
    arena::validate(&serde_json::to_vec(config)?)?;
    if ask("Activate this binding? Type yes to apply", "no")? != "yes" {
        return Err("Cancelled".into());
    }
    Ok(())
}
fn strings(value: &Value, default: &str) -> String {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.into())
}
fn current(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok(include_bytes!("../../arena/default.json").to_vec())
        }
        Err(e) => Err(e.into()),
    }
}
pub fn run(args: &[String]) -> Result<()> {
    let root = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into());
    if let [cmd, file] = args {
        if cmd == "check" {
            arena::validate(&fs::read(file)?)?;
            println!("Valid arena bindings");
            return Ok(());
        }
    }
    if let Some(mounted) = std::env::var_os("ARENA_CONFIG") {
        if args == ["list"] {
            println!("{}", fs::read_to_string(mounted)?);
            return Ok(());
        }
        return Err(
            "ARENA_CONFIG is externally managed. Edit the mounted configuration at its source."
                .into(),
        );
    }
    let path = Path::new(&root).join("arena.json");
    let original = current(&path)?;
    let mut config: Value = serde_json::from_slice(&original)?;
    match args {
        [cmd] if cmd == "list" => {
            println!("{}", serde_json::to_string_pretty(&config)?);
            return Ok(());
        }
        [cmd, key] if cmd == "configure" => configure(&mut config, key)?,
        [cmd, file] if cmd == "apply" => {
            let bytes = fs::read(file)?;
            arena::validate(&bytes)?;
            let next: Value = serde_json::from_slice(&bytes)?;
            if next["node"] != config["node"] && path.exists() {
                return Err("Change node identity only when stopped".into());
            }
            config = next;
        }
        _ => {
            return Err(
                "Usage: arena_node [list | configure GAME | check FILE | apply FILE]".into(),
            )
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&config)?;
    bytes.push(b'\n');
    arena::validate(&bytes)?;
    fs::create_dir_all(&root)?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)?;
    out.write_all(&bytes)?;
    out.sync_all()?;
    if current(&path)? != original {
        fs::remove_file(tmp)?;
        return Err("Configuration changed, reload it first".into());
    }
    fs::rename(tmp, &path)?;
    println!(
        "Updated {}. New allocations pick up valid changes within two seconds.",
        path.display()
    );
    Ok(())
}
