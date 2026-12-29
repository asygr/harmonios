use super::shell::{DarwinFs, ShellState};

fn read_cmd_input(file_arg: Option<&str>, stdin_buf: &str, st: &mut ShellState, cmd: &str) -> Result<String, String> {
    if let Some(f) = file_arg {
        let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
        match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
            Some(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            None => {
                st.last_status = 1;
                Err(format!("{cmd}: {f}: No such file or directory\n"))
            }
        }
    } else {
        Ok(stdin_buf.to_string())
    }
}

pub(super) fn cmd_sort(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let mut reverse = false;
    let mut numeric = false;
    let mut unique = false;
    let mut file_arg = None;
    for a in &args[1..] {
        if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            for ch in a[1..].chars() {
                match ch {
                    'r' => reverse = true,
                    'n' => numeric = true,
                    'u' => unique = true,
                    _ => {}
                }
            }
        } else {
            file_arg = Some(a.as_str());
        }
    }
    let content = match read_cmd_input(file_arg, stdin_buf, st, "sort") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut lines: Vec<&str> = content.lines().collect();
    if numeric {
        lines.sort_by(|a, b| {
            let fa = a.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let fb = b.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.cmp(b))
        });
    } else {
        lines.sort_unstable();
    }
    if reverse {
        lines.reverse();
    }
    if unique {
        lines.dedup();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (true, out)
}

pub(super) fn cmd_uniq(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let count = args.iter().any(|a| a == "-c");
    let file_arg = args.iter().skip(1).find(|a| !a.starts_with('-')).map(|s| s.as_str());
    let content = match read_cmd_input(file_arg, stdin_buf, st, "uniq") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut out = String::new();
    let mut prev: Option<&str> = None;
    let mut run = 0usize;
    let flush = |out: &mut String, prev: Option<&str>, run: usize, count: bool| {
        if let Some(line) = prev {
            if count {
                out.push_str(&format!("{run:7} {line}\n"));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
    };
    for line in content.lines() {
        if prev == Some(line) {
            run += 1;
        } else {
            flush(&mut out, prev, run, count);
            prev = Some(line);
            run = 1;
        }
    }
    flush(&mut out, prev, run, count);
    (true, out)
}

pub(super) fn cmd_cut(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let mut delim = '\t';
    let mut field_idx: Option<usize> = None;
    let mut file_arg: Option<&str> = None;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-d" && i + 1 < args.len() {
            if let Some(ch) = args[i + 1].chars().next() {
                delim = ch;
            }
            i += 2;
        } else if let Some(rest) = a.strip_prefix("-d") {
            if let Some(ch) = rest.chars().next() {
                delim = ch;
            }
            i += 1;
        } else if a == "-f" && i + 1 < args.len() {
            field_idx = args[i + 1].parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            i += 2;
        } else if let Some(rest) = a.strip_prefix("-f") {
            field_idx = rest.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            i += 1;
        } else if !a.starts_with('-') {
            file_arg = Some(a);
            i += 1;
        } else {
            i += 1;
        }
    }
    let Some(idx) = field_idx else {
        st.last_status = 1;
        return (true, "usage: cut [-d delim] -f <field> [file]\n".to_string());
    };
    let content = match read_cmd_input(file_arg, stdin_buf, st, "cut") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut out = String::new();
    for line in content.lines() {
        if let Some(field) = line.split(delim).nth(idx) {
            out.push_str(field);
        }
        out.push('\n');
    }
    (true, out)
}

fn expand_tr_set(spec: &str) -> Vec<char> {
    let chars: Vec<char> = spec.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i] <= chars[i + 2] {
            for c in chars[i]..=chars[i + 2] {
                out.push(c);
            }
            i += 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

pub(super) fn cmd_tr(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let delete = args.iter().any(|a| a == "-d");
    let pos: Vec<&str> = args[1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .collect();
    if delete {
        let Some(&set1) = pos.first() else {
            st.last_status = 1;
            return (true, "usage: tr [-d] set1 [set2]\n".to_string());
        };
        let del = expand_tr_set(set1);
        let filtered: String = stdin_buf.chars().filter(|c| !del.contains(c)).collect();
        return (true, filtered);
    }
    if pos.len() < 2 {
        st.last_status = 1;
        return (true, "usage: tr [-d] set1 [set2]\n".to_string());
    }
    let from = expand_tr_set(pos[0]);
    let to = expand_tr_set(pos[1]);
    if to.is_empty() {
        return (true, stdin_buf.to_string());
    }
    let mapped: String = stdin_buf
        .chars()
        .map(|c| {
            if let Some(idx) = from.iter().position(|&fc| fc == c) {
                to[idx.min(to.len() - 1)]
            } else {
                c
            }
        })
        .collect();
    (true, mapped)
}

