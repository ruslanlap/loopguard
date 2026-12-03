use serde_json::Value;
use std::{
    collections::VecDeque,
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::SystemTime,
};

const USAGE: &str = "usage: loopguard replay [-h] [--repeat-n N] path";
const HELP: &str = "\npositional arguments:\n  path          Path to a .jsonl file or directory.\n\noptions:\n  -h, --help    show this help message and exit\n  --repeat-n N  Consecutive failed bash threshold for REPEAT_ERROR (default:\n                3).";

fn argument_error(message: &str, replay: bool) -> u8 {
    if replay {
        eprintln!("{USAGE}\nloopguard replay: error: {message}");
    } else {
        eprintln!("usage: loopguard [-h] {{watch,replay}} ...\nloopguard: error: {message}");
    }
    2
}

fn parse_cli(mut args: impl Iterator<Item = String>) -> Result<(String, i64), u8> {
    if args.next().as_deref() != Some("replay") {
        eprintln!("{USAGE}");
        return Err(2);
    }
    let (mut path, mut threshold, mut literal) = (None, 3, false);
    let mut unknown = Vec::new();
    while let Some(arg) = args.next() {
        if !literal && matches!(arg.as_str(), "-h" | "--help") {
            println!("{USAGE}\n{HELP}");
            return Err(0);
        }
        if !literal && arg == "--" {
            literal = true;
            continue;
        }
        let (flag, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if !literal && flag.starts_with("--r") && "--repeat-n".starts_with(flag) {
            let raw = value
                .map(str::to_owned)
                .or_else(|| args.next())
                .ok_or_else(|| {
                    argument_error("argument --repeat-n: expected one argument", true)
                })?;
            if value.is_none()
                && raw.starts_with('-')
                && !raw[1..].chars().all(|c| c.is_ascii_digit())
            {
                return Err(argument_error(
                    "argument --repeat-n: expected one argument",
                    true,
                ));
            }
            // Python accepts underscores between digits in an integer literal.
            let digits = raw.trim().trim_start_matches(['+', '-']);
            let valid = !digits.is_empty()
                && digits
                    .split('_')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
            threshold = if valid {
                raw.trim()
                    .replace('_', "")
                    .parse()
                    .unwrap_or(if raw.trim().starts_with('-') {
                        i64::MIN
                    } else {
                        i64::MAX
                    })
            } else {
                let repr = if raw.contains('\'') {
                    format!("{raw:?}")
                } else {
                    format!("'{raw}'")
                };
                return Err(argument_error(
                    &format!("argument --repeat-n: invalid int value: {repr}"),
                    true,
                ));
            };
        } else if path.is_none()
            && (literal
                || !arg.starts_with('-')
                || arg == "-"
                || arg[1..].bytes().all(|b| b.is_ascii_digit()))
        {
            path = Some(arg);
        } else {
            unknown.push(arg);
        }
    }
    let path =
        path.ok_or_else(|| argument_error("the following arguments are required: path", true))?;
    if !unknown.is_empty() {
        return Err(argument_error(
            &format!("unrecognized arguments: {}", unknown.join(" ")),
            false,
        ));
    }
    Ok((path, threshold))
}

fn newest(directory: &Path) -> Option<PathBuf> {
    let mut dirs = vec![directory.to_path_buf()];
    let mut best: Option<(SystemTime, PathBuf)> = None;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                children.push(path);
            } else if entry.file_name().to_string_lossy().ends_with(".jsonl") && !path.is_dir() {
                if let Ok(time) = fs::metadata(&path).and_then(|m| m.modified()) {
                    if best.as_ref().is_none_or(|(old, _)| time > *old) {
                        best = Some((time, path));
                    }
                }
            }
        }
        dirs.extend(children.into_iter().rev());
    }
    best.map(|(_, path)| path)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
        Value::Number(v) => v.as_f64() != Some(0.0),
    }
}

fn args_or<'a>(obj: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .map(|key| &obj[*key])
        .find(|v| truthy(v))
        .unwrap_or(&Value::Null)
}

// Fingerprints are private to replay; compare canonical arguments without hashing.
fn canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            out.push(b'{');
            for (key, value) in map {
                serde_json::to_writer(&mut *out, key).expect("Vec cannot fail writes");
                out.push(b':');
                canonical(value, out);
                out.push(b',');
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for item in items {
                canonical(item, out);
                out.push(b',');
            }
            out.push(b']');
        }
        Value::Number(n) => {
            let repr = n.as_str();
            if repr.contains(['.', 'e', 'E']) {
                let bits = repr.parse::<f64>().expect("valid JSON number").to_bits();
                write!(out, "f{bits:x}").expect("Vec cannot fail writes");
            } else {
                out.extend_from_slice(if repr == "-0" { b"0" } else { repr.as_bytes() });
            }
        }
        _ => serde_json::to_writer(out, value).expect("Vec cannot fail writes"),
    }
}

fn replay_line(
    raw: &[u8],
    mut emit: impl FnMut(&Value, &Value, bool) -> io::Result<()>,
) -> io::Result<()> {
    let text = String::from_utf8_lossy(raw);
    let Ok(obj) = serde_json::from_str::<Value>(text.trim()) else {
        return Ok(());
    };
    let code = obj.get("exit_code").unwrap_or(&obj["return_code"]);
    let failed = code.as_number().is_some_and(|n| {
        !n.as_str().contains(['.', 'e', 'E']) && !matches!(n.as_str(), "0" | "-0")
    });
    let (tool, args) = if let Some(tool) = obj.get("tool") {
        (tool, args_or(&obj, &["tool_input", "tool_args"]))
    } else if let Some(tool) = obj.get("toolName") {
        (tool, args_or(&obj, &["toolArgs", "args"]))
    } else if obj["type"] == "tool_use" {
        (&obj["name"], &obj["input"])
    } else if obj["type"] == "function_call" {
        let raw = &obj["arguments"];
        let parsed = raw
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        return if truthy(&obj["name"]) {
            emit(&obj["name"], parsed.as_ref().unwrap_or(raw), failed)
        } else {
            Ok(())
        };
    } else if obj["functionCall"].is_object() {
        let call = &obj["functionCall"];
        (&call["name"], args_or(call, &["args", "parameters"]))
    } else {
        if let Some(blocks) = obj["message"]["content"].as_array() {
            for block in blocks {
                if block["type"] == "tool_use" && !block["name"].is_null() {
                    emit(&block["name"], &block["input"], failed)?;
                }
            }
        }
        return Ok(());
    };
    if truthy(tool) {
        emit(tool, args, failed)?;
    }
    Ok(())
}

fn replay(file: fs::File, threshold: i64, mut out: impl Write) -> io::Result<u8> {
    let mut input = BufReader::new(file);
    let mut raw = Vec::new();
    let mut window = VecDeque::with_capacity(20);
    let (mut line, mut streak, mut exit) = (0, 0, 0);
    while input.read_until(b'\n', &mut raw)? != 0 {
        let ended = raw.last() == Some(&b'\n');
        if ended {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
        }
        let mut chunks = raw.split(|b| *b == b'\r').peekable();
        while let Some(chunk) = chunks.next() {
            if !ended && chunk.is_empty() && chunks.peek().is_none() {
                break;
            }
            line += 1;
            replay_line(chunk, |tool, args, failed| {
                let display = match tool {
                    Value::String(s) => s.clone(),
                    Value::Bool(true) => "True".into(),
                    Value::Bool(false) => "False".into(),
                    _ => tool.to_string(),
                };
                let mut key = Vec::new();
                if args.is_object() {
                    canonical(args, &mut key);
                } else {
                    key.extend_from_slice(b"{}");
                }
                if window.len() == 20 {
                    window.pop_front();
                }
                window.push_back((display.clone(), key));
                let n = window.len();
                let oscillates = n >= 4
                    && window[n - 4] == window[n - 2]
                    && window[n - 3] == window[n - 1]
                    && window[n - 4] != window[n - 3];
                let mut counts = std::collections::HashMap::new();
                let loops = window.iter().any(|fp| {
                    let count = counts.entry(fp).or_insert(0);
                    *count += 1;
                    *count >= 3
                });
                streak = if tool == "bash" && failed {
                    streak + 1
                } else {
                    0
                };
                let verdict = if oscillates {
                    "⚠ OSCILLATION"
                } else if loops {
                    "⚠ LOOP"
                } else if streak >= threshold {
                    "⚠ REPEAT_ERROR"
                } else {
                    "ok"
                };
                if verdict != "ok" {
                    exit = 1;
                }
                writeln!(out, "{line:>4}  {display:<24} {verdict}")
            })?;
        }
        raw.clear();
    }
    Ok(exit)
}

fn run() -> u8 {
    let (target, threshold) = match parse_cli(env::args().skip(1)) {
        Ok(args) => args,
        Err(code) => return code,
    };
    let mut path = PathBuf::from(&target);
    if path.is_dir() {
        let Some(found) = newest(&path) else {
            eprintln!("[loopguard] No .jsonl files found under {target}");
            return 2;
        };
        path = found;
        eprintln!("[loopguard] Watching {}", path.display());
    }
    if !path.is_file() {
        eprintln!("[loopguard] File not found: {}", path.display());
        return 2;
    }
    match fs::File::open(&path).and_then(|file| replay(file, threshold, io::stdout().lock())) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("[loopguard] Cannot replay {}: {err}", path.display());
            2
        }
    }
}

fn main() -> ExitCode {
    ExitCode::from(run())
}
