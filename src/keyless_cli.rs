//! `keeptty keyless …`: add keys, tie them to hosts, allow hosts, read the log.

use std::fs;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::keyless::{self, KeyMeta, Secret, Store};
use crate::paths::{self, Paths};

const HELP: &str = "keeptty keyless: agents in keyless panes only ever see stand-in keys

  keeptty keyless add NAME --host HOST [--host HOST2] [--env VAR]
        save a real key (pasted, not shown) in the Keychain, tied to HOST.
        Panes see it as $VAR (default NAME_API_KEY) holding a stand-in.
  keeptty keyless list              keys, their hosts and stand-ins (never the real keys)
  keeptty keyless rm NAME           forget a key
  keeptty keyless allow HOST…  [-t %pane]   let keyless panes (or one pane) reach HOST
  keeptty keyless deny HOST…   [-t %pane]   take HOST off the list again
  keeptty keyless on | off          make every new pane keyless (or not)
  keeptty keyless log [-n 20] [-t %pane] [--json]   every key use and blocked host
  keeptty keyless status            the relay, the allow list and keyless panes
  keeptty keyless ca                path of keeptty's local CA certificate

  keeptty new --keyless             a keyless session (also: split, new-window)
  keeptty new --keyless=openai,gh   only these keys
  keeptty new --no-keyless          an ordinary pane even when keyless is on

Hosts: api.openai.com, *.openai.azure.com, host:8443; groups @agents and @code;
* allows every host (keys still only go to their own hosts).
";

fn all(args: &[String], name: &str) -> Vec<String> {
    let mut out = vec![];
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(v) = args.get(i + 1) {
                out.extend(v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from));
            }
            i += 2;
        } else if let Some(v) = args[i].strip_prefix(&format!("{name}=")) {
            out.extend(v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from));
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

fn positional(args: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if matches!(a.as_str(), "-t" | "-n" | "--host" | "--env") {
            skip = true;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            continue;
        }
        out.push(a.clone());
    }
    out
}

pub fn run(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let sub = args.get(1).map(String::as_str).unwrap_or("status");
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    match sub {
        "add" => add(&p, rest),
        "list" | "ls" => list(&p, rest),
        "rm" | "remove" => rm(&p, rest),
        "allow" | "deny" => allow(&p, sub == "allow", rest),
        "on" | "off" => {
            let mut c = keyless::load_config(&p.home);
            c.on = sub == "on";
            keyless::save_config(&p.home, &c)?;
            println!(
                "{}",
                if c.on {
                    "Keyless is on: every new pane gets stand-in keys (existing panes are unchanged; keeptty new --no-keyless for an ordinary one)."
                } else {
                    "Keyless is off for new panes (keeptty new --keyless still makes a keyless one)."
                }
            );
            Ok(0)
        }
        "log" => log(&p, rest),
        "status" => status(&p),
        "ca" => {
            println!("{}", keyless::dir(&p.home).join("ca.pem").display());
            Ok(0)
        }
        // Test helper (e2e and the demo): a throwaway CA and a server certificate for a
        // local fake API. Never used for real traffic.
        "selftest-certs" => selftest_certs(rest),
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(0)
        }
        _ => {
            eprint!("{HELP}");
            Ok(2)
        }
    }
}

fn add(p: &Paths, rest: &[String]) -> Result<i32> {
    let name = positional(rest).into_iter().next().ok_or_else(|| anyhow!("usage: keeptty keyless add NAME --host HOST [--env VAR]"))?;
    if !keyless::valid_name(&name) {
        bail!("key names use letters, digits, - and _ (like openai or github-ci)");
    }
    let hosts: Vec<String> = all(rest, "--host").into_iter().map(|h| h.to_ascii_lowercase()).collect();
    if hosts.is_empty() {
        bail!("--host is required: the only host this key may ever be sent to (like api.openai.com)");
    }
    if let Some(h) = hosts.iter().find(|h| !keyless::valid_key_host(h)) {
        bail!("{h}: a key must be tied to a specific host, like api.openai.com or *.openai.azure.com");
    }
    let env = match all(rest, "--env") {
        e if e.is_empty() => vec![keyless::env_name_for(&name)],
        e if e == ["none"] => vec![],
        e => e,
    };
    if let Some(e) = env.iter().find(|e| e.is_empty() || e.starts_with(|c: char| c.is_ascii_digit()) || !e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
        bail!("{e} is not an environment variable name");
    }
    let real = keyless::read_secret(&format!("Paste the real key for {name} (it won't be shown): "))?;
    let store = Store::get(&p.home);
    let mut secret = Secret { key: real, hosts: hosts.clone() };
    store.set(&name, &secret)?;
    let real = &secret.key;
    let mut cfg = keyless::load_config(&p.home);
    let keep = cfg.keys.iter().find(|k| k.name == name).map(|k| k.stand_in.clone()).filter(|_| !rest.iter().any(|a| a == "--new-stand-in"));
    let stand_in = keep.unwrap_or_else(|| keyless::stand_in_for(real));
    // Overwrite our copy of the real key before letting it go.
    unsafe { secret.key.as_bytes_mut().fill(b'0') };
    drop(secret);
    cfg.keys.retain(|k| k.name != name);
    cfg.keys.push(KeyMeta { name: name.clone(), hosts: hosts.clone(), env: env.clone(), stand_in: stand_in.clone(), added_ms: crate::persist::now_ms() });
    keyless::save_config(&p.home, &cfg)?;
    println!("Saved {name} in the {}.", store.describe());
    println!("  It only ever goes to: {}", hosts.join(", "));
    if env.is_empty() {
        println!("  Stand-in: {stand_in}");
    } else {
        println!("  Keyless panes see:    {}={stand_in}", env.join(", "));
    }
    println!("  The stand-in is useless outside keeptty: it is safe in .env files and agent logs.");
    if env.iter().any(|e| e == "ANTHROPIC_API_KEY") {
        println!("  Note: Claude Code in a keyless pane will see ANTHROPIC_API_KEY and may offer to use it instead of your Claude sign-in.");
    }
    if !cfg.on {
        println!("Start a keyless pane with: keeptty new --keyless   (or make every new pane keyless: keeptty keyless on)");
    }
    Ok(0)
}

fn list(p: &Paths, rest: &[String]) -> Result<i32> {
    let cfg = keyless::load_config(&p.home);
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&cfg)?);
        return Ok(0);
    }
    if cfg.keys.is_empty() {
        println!("No keys yet. Add one: keeptty keyless add openai --host api.openai.com");
        return Ok(0);
    }
    for k in &cfg.keys {
        println!("{}  →  {}", k.name, k.hosts.join(", "));
        println!("    {} = {}", if k.env.is_empty() { "(no env var)".into() } else { k.env.join(", ") }, k.stand_in);
    }
    println!("Real keys: {}. New panes keyless by default: {}.", Store::get(&p.home).describe(), if cfg.on { "yes" } else { "no" });
    Ok(0)
}

fn rm(p: &Paths, rest: &[String]) -> Result<i32> {
    let name = positional(rest).into_iter().next().ok_or_else(|| anyhow!("usage: keeptty keyless rm NAME"))?;
    let mut cfg = keyless::load_config(&p.home);
    let before = cfg.keys.len();
    cfg.keys.retain(|k| k.name != name);
    Store::get(&p.home).delete(&name)?;
    keyless::save_config(&p.home, &cfg)?;
    if cfg.keys.len() == before {
        println!("No key named {name}.");
        return Ok(1);
    }
    println!("Removed {name} (its stand-in no longer works).");
    Ok(0)
}

fn allow(p: &Paths, on: bool, rest: &[String]) -> Result<i32> {
    let hosts: Vec<String> = positional(rest).into_iter().map(|h| h.to_ascii_lowercase()).collect();
    if hosts.is_empty() {
        bail!("usage: keeptty keyless {} HOST… [-t %pane]", if on { "allow" } else { "deny" });
    }
    if let Some(t) = rest.iter().position(|a| a == "-t").and_then(|i| rest.get(i + 1)) {
        let mut q: Vec<&str> = vec!["keyless", if on { "allow" } else { "deny" }, "-t", t];
        q.extend(hosts.iter().map(String::as_str));
        match crate::client::query(&q)? {
            Some(out) => println!("{out}"),
            None => bail!("no keeptty server is running"),
        }
        return Ok(0);
    }
    let mut cfg = keyless::load_config(&p.home);
    for h in &hosts {
        cfg.allow.retain(|x| x != h);
        if on {
            cfg.allow.push(h.clone());
        }
    }
    keyless::save_config(&p.home, &cfg)?;
    println!("Keyless panes may reach: {}", cfg.allow.join(" "));
    if on && hosts.iter().any(|h| h == "*") {
        println!("(Every host is allowed now; keys still only go to the hosts they are tied to.)");
    }
    Ok(0)
}

fn hms(ms: u64) -> String {
    crate::history::fmt_when(ms, crate::persist::now_ms())
}

fn log(p: &Paths, rest: &[String]) -> Result<i32> {
    let n: usize = rest.iter().position(|a| a == "-n").and_then(|i| rest.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(20);
    let pane: Option<u64> = rest.iter().position(|a| a == "-t").and_then(|i| rest.get(i + 1)).and_then(|t| t.trim_start_matches('%').parse().ok());
    let dir = keyless::dir(&p.home);
    let mut lines: Vec<String> = vec![];
    for f in ["log.1.jsonl", "log.jsonl"] {
        if let Ok(s) = fs::read_to_string(dir.join(f)) {
            lines.extend(s.lines().map(String::from));
        }
    }
    let entries: Vec<Value> = lines.iter().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| pane.is_none_or(|id| v["pane"].as_u64() == Some(id))).collect();
    let start = entries.len().saturating_sub(n);
    if rest.iter().any(|a| a == "--json") {
        for e in &entries[start..] {
            println!("{e}");
        }
        return Ok(0);
    }
    if entries.is_empty() {
        println!("Nothing logged yet.");
        return Ok(0);
    }
    for e in &entries[start..] {
        let when = hms(e["ms"].as_u64().unwrap_or(0));
        let pane = e["pane"].as_u64().map(|p| format!("%{p}")).unwrap_or_else(|| "-".into());
        let action = e["action"].as_str().unwrap_or("?");
        let host = e["host"].as_str().unwrap_or("");
        let mut line = format!("{when}  {pane:>4}  {action:<12} {host}");
        if let Some(m) = e["method"].as_str() {
            line.push_str(&format!("  {m} {}", e["path"].as_str().unwrap_or("")));
        }
        if let Some(s) = e["status"].as_u64() {
            line.push_str(&format!(" → {s}"));
        }
        let keys: Vec<&str> = e["keys"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !keys.is_empty() {
            line.push_str(&format!("  key {}", keys.join(", ")));
        }
        let kept: Vec<&str> = e["kept"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !kept.is_empty() {
            line.push_str(&format!("  ({} stand-in sent here, NOT swapped)", kept.join(", ")));
        }
        if e["masked"].as_u64().unwrap_or(0) > 0 {
            line.push_str(&format!("  masked {}", e["masked"]));
        }
        if let Some(err) = e["error"].as_str() {
            line.push_str(&format!("  error: {err}"));
        }
        println!("{line}");
    }
    Ok(0)
}

fn status(p: &Paths) -> Result<i32> {
    let cfg = keyless::load_config(&p.home);
    println!("Keyless: new panes keyless by default: {}", if cfg.on { "yes" } else { "no (keeptty new --keyless)" });
    println!("Real keys: {} · {} key(s): {}", Store::get(&p.home).describe(), cfg.keys.len(), cfg.keys.iter().map(|k| format!("{} → {}", k.name, k.hosts.join(","))).collect::<Vec<_>>().join(" · "));
    println!("Allowed hosts: {}", cfg.allow.join(" "));
    match crate::client::query(&["keyless", "status"])? {
        None => println!("No keeptty server is running."),
        Some(out) => {
            let v: Value = serde_json::from_str(&out).unwrap_or_default();
            match v["relay"].as_object() {
                Some(r) => println!("Relay: 127.0.0.1:{} · CA {}", r["port"], r["ca"].as_str().unwrap_or("")),
                None => println!("Relay: not started (it starts with the first keyless pane)."),
            }
            let panes = v["panes"].as_array().cloned().unwrap_or_default();
            if panes.is_empty() {
                println!("No keyless panes.");
            }
            for x in panes {
                let k = &x["keyless"];
                let s = &k["stats"];
                println!(
                    "  %{}  keys: {}  extra hosts: {}  · swapped {} · blocked {} · masked {}",
                    x["pane"],
                    k["keys"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(",")).unwrap_or_else(|| "all".into()),
                    k["allow"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(",")).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                    s["swapped"],
                    s["blocked"],
                    s["masked"]
                );
            }
        }
    }
    Ok(0)
}

fn selftest_certs(rest: &[String]) -> Result<i32> {
    use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair};
    let dir = rest.first().ok_or_else(|| anyhow!("usage: keeptty keyless selftest-certs DIR host,host"))?;
    let hosts: Vec<String> = rest.get(1).map(|h| h.split(',').map(String::from).collect()).unwrap_or_default();
    fs::create_dir_all(dir)?;
    let ca_key = KeyPair::generate()?;
    let mut cp = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "keeptty keyless TEST upstream CA (fake API only)");
    cp.distinguished_name = dn;
    cp.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = cp.self_signed(&ca_key)?;
    let key = KeyPair::generate()?;
    let mut sp = CertificateParams::new(hosts)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "fake API");
    sp.distinguished_name = dn;
    sp.use_authority_key_identifier_extension = true;
    let srv = sp.signed_by(&key, &ca, &ca_key)?;
    let d = std::path::Path::new(dir);
    fs::write(d.join("ca.pem"), ca.pem())?;
    fs::write(d.join("server.pem"), srv.pem())?;
    fs::write(d.join("server-key.pem"), key.serialize_pem())?;
    Ok(0)
}
