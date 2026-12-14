//! Subprocess environment filtering (`shell_environment_policy`), including Windows & POSIX core env keys.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShellEnvironmentPolicy {
    pub inherit: Option<String>,
    pub ignore_default_excludes: Option<bool>,
    pub exclude: Option<Vec<String>>,
    pub include_only: Option<Vec<String>>,
    pub set: Option<HashMap<String, Option<String>>>,
}

fn is_core_var(key: &str) -> bool {
    const CORE: &[&str] = &[
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LOGNAME",
        "PATH",
        "SHELL",
        "TERM",
        "TMPDIR",
        "USER",
        "TZ",
        "FREEHAND_HOME",
        "FREEHAND_SESSION",
        // Native Windows essentials so subprocesses, Python/Node, cmd/bash, and TEMP work under "core".
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "USERNAME",
        "TEMP",
        "TMP",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "COMMONPROGRAMFILES",
        "OS",
    ];
    let upper = key.to_ascii_uppercase();
    CORE.iter().any(|c| *c == upper)
}

/// Wildcard matching (`*` and `?`) applied case-insensitively on upper-cased patterns.
fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_uppercase().chars().collect();
    let t: Vec<char> = text.to_ascii_uppercase().chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// Filters `env` according to `shell_environment_policy`.
pub fn filter_env(
    env: &HashMap<String, String>,
    policy: Option<&ShellEnvironmentPolicy>,
) -> HashMap<String, String> {
    let Some(policy) = policy else {
        return env.clone();
    };
    let inherit = policy
        .inherit
        .as_deref()
        .unwrap_or("all")
        .to_ascii_lowercase();
    let mut out: HashMap<String, String> = match inherit.as_str() {
        "none" => HashMap::new(),
        "core" => env
            .iter()
            .filter(|(k, _)| is_core_var(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => env.clone(),
    };

    let mut excludes: Vec<String> = if policy.ignore_default_excludes == Some(false) {
        vec!["*KEY*".into(), "*SECRET*".into(), "*TOKEN*".into()]
    } else {
        Vec::new()
    };
    if let Some(extra) = &policy.exclude {
        excludes.extend(extra.iter().cloned());
    }
    if !excludes.is_empty() {
        out.retain(|k, _| !excludes.iter().any(|pat| glob_match_ci(pat, k)));
    }
    if let Some(only) = &policy.include_only {
        if !only.is_empty() {
            out.retain(|k, _| only.iter().any(|pat| glob_match_ci(pat, k)));
        }
    }
    if let Some(set_map) = &policy.set {
        let mut keys_seen: HashSet<String> = out.keys().map(|k| k.to_ascii_uppercase()).collect();
        for (k, v) in set_map {
            if let Some(val) = v {
                let upper = k.to_ascii_uppercase();
                if keys_seen.contains(&upper) {
                    out.retain(|ek, _| !ek.eq_ignore_ascii_case(k));
                }
                keys_seen.insert(upper);
                out.insert(k.clone(), val.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_env_respects_defaults_and_excludes() {
        let mut env = HashMap::new();
        env.insert("PATH".into(), "C:\\Windows".into());
        env.insert("OPENAI_API_KEY".into(), "sk-secret".into());
        env.insert("MY_VAR".into(), "1".into());

        let policy = ShellEnvironmentPolicy {
            inherit: Some("all".into()),
            ignore_default_excludes: Some(false),
            ..Default::default()
        };
        let filtered = filter_env(&env, Some(&policy));
        assert!(filtered.contains_key("PATH"));
        assert!(filtered.contains_key("MY_VAR"));
        assert!(!filtered.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn filter_env_core_and_set() {
        let mut env = HashMap::new();
        env.insert("USERPROFILE".into(), "C:\\Users\\alice".into());
        env.insert("CUSTOM_FOO".into(), "bar".into());

        let mut set = HashMap::new();
        set.insert("INJECTED".into(), Some("yes".into()));
        let policy = ShellEnvironmentPolicy {
            inherit: Some("core".into()),
            set: Some(set),
            ..Default::default()
        };
        let filtered = filter_env(&env, Some(&policy));
        assert!(filtered.contains_key("USERPROFILE"));
        assert!(!filtered.contains_key("CUSTOM_FOO"));
        assert_eq!(filtered.get("INJECTED").map(String::as_str), Some("yes"));
    }
}
