//! Keyless inside the daemon: which panes are keyless, their environment, masking their
//! output, and what the relay reports (the status bar flashes blocked hosts).

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::keyless::{self, PaneRule};
use crate::pane::Pane;
use crate::relay::{self, Event};
use crate::server::{opt, pane_ref, Server};

fn note(s: &str) {
    eprintln!("[{}] {s}", crate::persist::now_ms());
}

impl Server {
    /// The relay, started the first time a keyless pane needs it.
    pub fn relay(&mut self) -> Option<Arc<relay::Shared>> {
        if self.relay.is_none() {
            match relay::start(&self.p.home, self.tx.clone(), self.handoff_relay.take()) {
                Ok(r) => {
                    note(&format!("keyless relay on 127.0.0.1:{}", r.port));
                    self.relay = Some(r);
                }
                Err(e) => note(&format!("keyless relay failed to start: {e:#}")),
            }
        }
        self.relay.clone()
    }

    /// Whether the pane about to start is keyless: an explicit flag, else the pane it was
    /// split from, else `keeptty keyless on`.
    pub fn take_keyless(&mut self) -> Option<PaneRule> {
        match self.pending_keyless.take() {
            Some(x) => x,
            None => keyless::load_config(&self.p.home).on.then(PaneRule::default),
        }
    }

    /// A pane split from a keyless pane is keyless too (Claude's agent-team teammates).
    pub fn inherit_keyless(&mut self, from: u32) {
        if self.pending_keyless.is_none() {
            if let Some(r) = self.panes.get(&from).and_then(|p| p.keyless.clone()) {
                self.pending_keyless = Some(Some(PaneRule { token: String::new(), ..r }));
            }
        }
    }

    /// `--keyless`, `--keyless=key1,key2` or `--no-keyless` before `--`.
    pub fn keyless_flag(&mut self, rest: &[String]) -> Result<(), String> {
        self.pending_keyless = None;
        for a in rest.iter().take_while(|a| *a != "--") {
            if a == "--no-keyless" {
                self.pending_keyless = Some(None);
            } else if a == "--keyless" {
                self.pending_keyless = Some(Some(PaneRule::default()));
            } else if let Some(list) = a.strip_prefix("--keyless=") {
                let names: Vec<String> = list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
                let cfg = keyless::load_config(&self.p.home);
                if let Some(bad) = names.iter().find(|n| !cfg.keys.iter().any(|k| &k.name == *n)) {
                    return Err(format!("keyless: no key named {bad} (see keeptty keyless list)"));
                }
                self.pending_keyless = Some(Some(PaneRule { keys: Some(names), ..Default::default() }));
            }
        }
        Ok(())
    }

    /// Registers a keyless pane with the relay and returns its shell's environment.
    pub fn keyless_env(&mut self, id: u32, rule: &mut PaneRule) -> Vec<(String, String)> {
        let Some(r) = self.relay() else { return vec![] };
        rule.token = keyless::random(24);
        r.panes.write().unwrap().insert(rule.token.clone(), (id, rule.clone()));
        r.preload();
        relay::pane_env(&r, id, rule)
    }

    /// A keyless pane taken over from an older daemon: its token (in the shell's proxy
    /// address) stays valid.
    pub fn keyless_adopt(&mut self, id: u32, rule: &PaneRule) -> bool {
        let Some(r) = self.relay() else { return false };
        r.panes.write().unwrap().insert(rule.token.clone(), (id, rule.clone()));
        r.preload();
        true
    }

    pub fn keyless_forget(&self, rule: &Option<PaneRule>) {
        if let (Some(r), Some(rule)) = (&self.relay, rule) {
            r.panes.write().unwrap().remove(&rule.token);
        }
    }

    /// Masks real keys in a pane's output before the screen and the history see it.
    pub fn mask_output(&mut self, id: u32, data: &[u8]) -> Vec<u8> {
        let Some(masks) = self.relay.as_ref().map(|r| r.masks()) else { return data.to_vec() };
        let Some(p) = self.panes.get_mut(&id) else { return data.to_vec() };
        if masks.is_empty() && p.mask.hold.is_empty() {
            return data.to_vec();
        }
        let before = p.mask.masked;
        let out = p.mask.push(data, &masks, 4);
        p.mask_at = (!p.mask.hold.is_empty()).then(Instant::now);
        let n = p.mask.masked - before;
        if n > 0 {
            p.kl.masked += n as u32;
            self.flash_all(format!("keyless: hid a real key printed in %{id}"));
        }
        out
    }

    fn flash_all(&mut self, s: String) {
        for c in self.clients.values_mut().filter(|c| c.attached) {
            c.flash(s.clone());
        }
        self.dirty_render = true;
    }

    pub fn on_keyless(&mut self, e: Event) {
        let (pane, flash) = match &e {
            Event::Blocked { pane, host } => (*pane, Some(format!("keyless: %{pane} blocked {host} · to allow: keeptty keyless allow {host}"))),
            Event::Kept { pane, host, keys } => (*pane, Some(format!("keyless: %{pane} sent {}'s stand-in to {host}; not swapped", keys.join(", ")))),
            Event::Swapped { pane, .. } => (*pane, None),
            Event::Masked { pane, host, .. } => (*pane, Some(format!("keyless: hid a real key in a reply from {host} to %{pane}"))),
            Event::TlsRefused { pane, host } => (*pane, Some(format!("keyless: a program in %{pane} doesn't trust keeptty's CA; {host} failed closed"))),
        };
        if let Some(p) = self.panes.get_mut(&pane) {
            match e {
                Event::Blocked { host, .. } => {
                    p.kl.blocked += 1;
                    p.kl.last_blocked = Some(host);
                }
                Event::Kept { .. } => p.kl.kept += 1,
                Event::Swapped { host, keys, .. } => {
                    p.kl.swapped += 1;
                    p.kl.last_swap = Some(format!("{} → {host}", keys.join(",")));
                }
                Event::Masked { n, .. } => p.kl.masked += n as u32,
                Event::TlsRefused { .. } => p.kl.tls_refused += 1,
            }
        }
        if let Some(f) = flash {
            self.flash_all(f);
        }
    }

    pub fn keyless_json(&self, p: &Pane) -> Value {
        match &p.keyless {
            None => Value::Null,
            Some(r) => json!({ "keys": r.keys, "allow": r.allow, "stats": p.kl }),
        }
    }

    /// `keeptty keyless status|allow|deny` as the daemon sees them.
    pub fn keyless_cmd(&mut self, rest: &[String], v: &Value) -> (i32, String) {
        let sub = rest.first().map(String::as_str).unwrap_or("status");
        match sub {
            "status" => {
                let panes: Vec<Value> = {
                    let mut ids: Vec<&u32> = self.panes.keys().collect();
                    ids.sort();
                    ids.into_iter().filter_map(|id| self.panes.get(id).filter(|p| p.keyless.is_some()).map(|p| json!({ "pane": id, "keyless": self.keyless_json(p) }))).collect()
                };
                let out = json!({
                    "relay": self.relay.as_ref().map(|r| json!({ "port": r.port, "ca": r.ca_path, "bundle": r.bundle_path })),
                    "panes": panes,
                });
                (0, out.to_string())
            }
            "allow" | "deny" => {
                let args = &rest[1..];
                let Some(id) = opt(args, "-t").as_deref().and_then(pane_ref).or_else(|| v["pane"].as_str().and_then(pane_ref)) else {
                    return (1, "which pane? -t %N".into());
                };
                let hosts: Vec<String> = {
                    let mut skip = false;
                    args.iter()
                        .filter(|a| {
                            if skip {
                                skip = false;
                                return false;
                            }
                            if *a == "-t" {
                                skip = true;
                                return false;
                            }
                            true
                        })
                        .cloned()
                        .collect()
                };
                if hosts.is_empty() {
                    return (1, "no hosts given".into());
                }
                let Some(p) = self.panes.get_mut(&id) else { return (1, format!("no pane %{id}")) };
                let Some(rule) = p.keyless.as_mut() else { return (1, format!("%{id} is not a keyless pane")) };
                for h in hosts {
                    rule.allow.retain(|x| *x != h);
                    if sub == "allow" {
                        rule.allow.push(h);
                    }
                }
                let rule = rule.clone();
                if let Some(r) = &self.relay {
                    r.panes.write().unwrap().insert(rule.token.clone(), (id, rule.clone()));
                }
                self.dirty_state = true;
                (0, format!("%{id} also allows: {}", if rule.allow.is_empty() { "(nothing extra)".into() } else { rule.allow.join(" ") }))
            }
            _ => (1, format!("keyless: unknown command {sub}")),
        }
    }
}
