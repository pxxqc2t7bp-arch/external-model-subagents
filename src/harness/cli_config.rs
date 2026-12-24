use super::RunRequest;
use crate::sandbox::CommandSpec;
use serde_json::Value;
use std::{path::Path, time::Duration};

// Both CLIs have version-dependent headless flags. Probe only the executable
// and its launcher prefix, never a prompt, session, or requested setting.
pub(super) fn config_args(
    harness: &str,
    program: &Path,
    prefix: &[String],
    req: &RunRequest,
) -> Result<Vec<String>, String> {
    let explicit = req.model.is_some() || req.effort.is_some();
    let mut flags = Vec::new();
    // ZCode 0.18 validates this option even for --help but omits it
    // from the printed help. Its plain JSON summary omits model IDs.
    let help = if harness == "zcode" {
        let mut stream = prefix.to_vec();
        stream.extend(["--output-format".into(), "stream-json".into()]);
        match probe(harness, program, stream, req) {
            Ok(help) => {
                flags.extend(["--output-format".to_owned(), "stream-json".to_owned()]);
                help
            }
            Err(_) => {
                flags.push("--json".to_owned());
                if !explicit {
                    return Ok(flags);
                }
                probe(harness, program, prefix.to_vec(), req)?
            }
        }
    } else if explicit {
        probe(harness, program, prefix.to_vec(), req)?
    } else {
        return Ok(flags);
    };
    add_settings(harness, req, &help, &mut flags)?;
    Ok(flags)
}

fn probe(
    harness: &str,
    program: &Path,
    mut args: Vec<String>,
    req: &RunRequest,
) -> Result<String, String> {
    args.push("--help".into());
    let probe = CommandSpec {
        program: program.into(),
        args,
        cwd: req.cwd.clone(),
        envs: Vec::new(),
        env_remove: vec!["CLAUDECODE".into()],
        stdin_data: None,
        temp_files: Vec::new(),
        output_file: None,
    };
    let mut help = String::new();
    let outcome = crate::sandbox::run_supervised(
        &probe,
        Duration::from_secs(5),
        Duration::ZERO,
        Default::default(),
        |line, truncated| {
            if !truncated && help.len() + line.len() <= 128 * 1024 {
                help.push_str(line);
                help.push('\n');
            }
        },
    )
    .map_err(|e| format!("{harness}: cannot verify model/effort via --help: {e}"))?;
    if outcome.exit_code != 0 || outcome.timed_out {
        return Err(format!("{harness}: cannot verify model/effort via --help"));
    }
    if help.trim().is_empty() {
        help = outcome.stderr_tail;
    }
    Ok(help)
}

fn add_settings(
    harness: &str,
    req: &RunRequest,
    help: &str,
    flags: &mut Vec<String>,
) -> Result<(), String> {
    let effort = req.effort.as_ref().map(|s| s.to_ascii_lowercase());
    for (flag, value) in [("--model", &req.model), ("--effort", &effort)] {
        let Some(value) = value else { continue };
        let description = option_help(help, flag)
            .ok_or_else(|| format!("{harness}: installed headless CLI does not support {flag}"))?;
        let valid = !value.is_empty()
            && !value.starts_with('-')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.@:/+[]".contains(c));
        let supported = valid
            && match explicit_choices(&description, flag) {
                Some(list) => list
                    .split([',', '|'])
                    .any(|item| item.trim().trim_matches(['\'', '"']) == value),
                // An open model argument can name an uncached gateway deployment.
                None if flag == "--model" => true,
                None => matches!(value.as_str(), "low" | "medium" | "high" | "xhigh" | "max"),
            };
        if !supported {
            return Err(format!("{harness}: unsupported {flag} '{value}'"));
        }
        flags.extend([flag.into(), value.clone()]);
    }
    Ok(())
}

fn option_help(help: &str, flag: &str) -> Option<String> {
    let mut lines = help.lines().map(str::trim);
    let line = lines.find(|line| {
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else {
            return false;
        };
        let name = if first.starts_with('-') && first.ends_with(',') {
            words.next().unwrap_or_default()
        } else {
            first
        };
        name.split('=').next() == Some(flag)
    })?;
    let mut description = line.to_owned();
    for next in lines.take_while(|line| !line.is_empty() && !line.starts_with(['-', '/'])) {
        description.push(' ');
        description.push_str(next);
    }
    Some(description)
}

// Distinguish CLI choices from examples such as Claude's "(e.g. 'opus', ...)".
pub(super) fn explicit_choices<'a>(description: &'a str, flag: &str) -> Option<&'a str> {
    let (_, tail) = description.split_once(flag)?;
    let arg = tail.trim_start_matches([' ', '=', '\t']);
    if arg.starts_with(['<', '[', '{']) {
        let list = arg[1..].split(['>', ']', '}']).next()?;
        if list.contains([',', '|']) {
            return Some(list);
        }
    }
    let lower = tail.to_ascii_lowercase();
    for marker in [
        "choices:",
        "possible values:",
        "supported values:",
        "one of:",
    ] {
        if let Some(index) = lower.find(marker) {
            return tail[index + marker.len()..]
                .split([')', ']', '}', ';'])
                .next();
        }
    }
    if flag == "--effort" {
        for segment in tail.split('(').skip(1) {
            let list = segment.split(')').next()?;
            if list.contains([',', '|']) && !list.contains(':') {
                return Some(list);
            }
        }
    }
    None
}

pub(super) fn reported_effort(v: &Value) -> Option<&str> {
    [
        "effort",
        "effortLevel",
        "effort_level",
        "reasoningEffort",
        "reasoning_effort",
        "model_reasoning_effort",
        "thoughtLevel",
    ]
    .iter()
    .find_map(|key| v[*key].as_str())
}
