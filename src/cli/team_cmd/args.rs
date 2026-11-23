//! Argument parsing for the team verbs (hand-rolled, like the other headless
//! verbs). One spec per verb: which flags are switches, which take a value.

use std::collections::{HashMap, HashSet};

use super::Usage;

/// Flags every verb accepts besides its own.
const COMMON_SWITCHES: &[&str] = &["json"];
const COMMON_VALUES: &[&str] = &["team"];

#[derive(Debug, Default, Clone)]
pub struct Spec {
    pub switches: &'static [&'static str],
    pub values: &'static [&'static str],
}

#[derive(Debug, Default, Clone)]
pub struct Parsed {
    /// Positional arguments in order.
    pub pos: Vec<String>,
    switches: HashSet<String>,
    values: HashMap<String, Vec<String>>,
}

impl Parsed {
    pub fn switch(&self, name: &str) -> bool {
        self.switches.contains(name)
    }

    /// The last value given for a value flag.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    /// Every value of a repeatable flag, in order.
    pub fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn json(&self) -> bool {
        self.switch("json")
    }

    /// Exactly `n` positional arguments, else a usage error naming `usage`.
    pub fn exactly(&self, n: usize, usage: &str) -> Result<&[String], Usage> {
        if self.pos.len() == n {
            Ok(&self.pos)
        } else {
            Err(Usage(format!("usage: {usage}")))
        }
    }
}

/// Parse `args` against `spec`. `--flag=value` and `--flag value` both work;
/// `--` ends flag parsing. An unknown flag is a usage error.
pub fn parse(args: &[String], spec: &Spec) -> Result<Parsed, Usage> {
    let mut out = Parsed::default();
    let mut i = 0;
    let mut literal = false;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if literal || !a.starts_with("--") || a == "--" {
            if a == "--" && !literal {
                literal = true;
            } else {
                out.pos.push(a.clone());
            }
            continue;
        }
        let (name, inline) = match a[2..].split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (&a[2..], None),
        };
        let is_switch = spec.switches.contains(&name) || COMMON_SWITCHES.contains(&name);
        let is_value = spec.values.contains(&name) || COMMON_VALUES.contains(&name);
        if is_switch {
            if inline.is_some() {
                return Err(Usage(format!("--{name} takes no value")));
            }
            out.switches.insert(name.to_string());
        } else if is_value {
            let v = match inline {
                Some(v) => v,
                None => {
                    let v = args
                        .get(i)
                        .ok_or_else(|| Usage(format!("--{name} requires a value")))?
                        .clone();
                    i += 1;
                    v
                }
            };
            out.values.entry(name.to_string()).or_default().push(v);
        } else {
            return Err(Usage(format!("unknown option --{name}")));
        }
    }
    Ok(out)
}
