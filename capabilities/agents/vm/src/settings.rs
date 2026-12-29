//! The managed settings written into every task VM (ADR 0053 R8). They help the session keep to the rules; the boundary is the
//! VM, its network and the checks of the bundle (R10).

use serde_json::{Value, json};

use crate::{OUT, REPO};

pub(crate) fn managed(extra_allow: &[String]) -> Value {
    // `//` = a path from the root of the file system
    let inside = |path: &str| format!("Edit(/{REPO}/{path})");
    let mut allow = vec![
        "Read".to_string(),
        "Glob".into(),
        "Grep".into(),
        inside("**"),
        format!("Edit(/{OUT}/**)"),
    ];
    for command in [
        "git status",
        "git diff",
        "git log",
        "git show",
        "git add",
        "git commit",
        "git mv",
        "git rm",
        "git restore",
    ] {
        allow.push(format!("Bash({command} *)"));
    }
    allow.extend(extra_allow.iter().cloned());
    json!({
        "attribution": {"commit": "", "pr": "", "sessionUrl": false},
        "allowManagedPermissionRulesOnly": true,
        "allowManagedHooksOnly": true,
        "permissions": {
            "disableBypassPermissionsMode": "disable",
            "defaultMode": "dontAsk",
            "allow": allow,
            "deny": [
                inside(".claude/**"),
                inside(".github/**"),
                inside("**/CLAUDE.md"),
                "Bash(git push *)",
            ],
        },
    })
}
