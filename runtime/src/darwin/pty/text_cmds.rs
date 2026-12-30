use super::parse_clap;
use super::shell::{DarwinFs, ShellState};
use clap::Parser;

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

#[derive(Parser)]
#[command(
    name = "sort",
    about = "Sort lines of text files",
    disable_version_flag = true
)]
struct SortCli {
    /// Reverse the result of comparisons.
    #[arg(short = 'r', long = "reverse")]
    reverse: bool,
    /// Compare according to string numerical value.
    #[arg(short = 'n', long = "numeric-sort")]
    numeric: bool,
    /// Output only the first of an equal run.
    #[arg(short = 'u', long = "unique")]
    unique: bool,
    /// Input file (reads stdin if omitted).
    file: Option<String>,
}

pub(super) fn cmd_sort(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<SortCli>(args, st) {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let content = match read_cmd_input(cli.file.as_deref(), stdin_buf, st, "sort") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut lines: Vec<&str> = content.lines().collect();
    if cli.numeric {
        lines.sort_by(|a, b| {
            let fa = a.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let fb = b.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.cmp(b))
        });
    } else {
        lines.sort_unstable();
    }
    if cli.reverse {
        lines.reverse();
    }
    if cli.unique {
        lines.dedup();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (true, out)
}

#[derive(Parser)]
#[command(
    name = "uniq",
    about = "Report or omit repeated lines",
    disable_version_flag = true
)]
struct UniqCli {
    /// Prefix lines by the number of occurrences.
    #[arg(short = 'c', long = "count")]
    count: bool,
    /// Input file (reads stdin if omitted).
    file: Option<String>,
}

pub(super) fn cmd_uniq(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<UniqCli>(args, st) {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let content = match read_cmd_input(cli.file.as_deref(), stdin_buf, st, "uniq") {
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
            flush(&mut out, prev, run, cli.count);
            prev = Some(line);
            run = 1;
        }
    }
    flush(&mut out, prev, run, cli.count);
    (true, out)
}

#[derive(Parser)]
#[command(
    name = "cut",
    about = "Cut out selected portions of each line",
    disable_version_flag = true
)]
struct CutCli {
    /// Field delimiter (default: tab).
    #[arg(short = 'd', long = "delimiter")]
    delim: Option<String>,
    /// Select only this 1-based field.
    #[arg(short = 'f', long = "fields", required = true)]
    field: String,
    /// Input file (reads stdin if omitted).
    file: Option<String>,
}

pub(super) fn cmd_cut(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<CutCli>(args, st) {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let delim = cli
        .delim
        .as_deref()
        .and_then(|s| s.chars().next())
        .unwrap_or('\t');
    let Some(idx) = cli.field.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
        st.last_status = 1;
        return (true, "usage: cut [-d delim] -f <field> [file]\n".to_string());
    };
    let content = match read_cmd_input(cli.file.as_deref(), stdin_buf, st, "cut") {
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

#[derive(Parser)]
#[command(
    name = "tr",
    about = "Translate or delete characters",
    disable_version_flag = true
)]
struct TrCli {
    /// Delete characters in SET1; do not translate.
    #[arg(short = 'd', long = "delete")]
    delete: bool,
    /// First character set.
    set1: Option<String>,
    /// Second character set.
    set2: Option<String>,
}

pub(super) fn cmd_tr(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<TrCli>(args, st) {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    if cli.delete {
        let Some(set1) = cli.set1.as_deref() else {
            st.last_status = 1;
            return (true, "usage: tr [-d] set1 [set2]\n".to_string());
        };
        let del = expand_tr_set(set1);
        let filtered: String = stdin_buf.chars().filter(|c| !del.contains(c)).collect();
        return (true, filtered);
    }
    let (Some(set1), Some(set2)) = (cli.set1.as_deref(), cli.set2.as_deref()) else {
        st.last_status = 1;
        return (true, "usage: tr [-d] set1 [set2]\n".to_string());
    };
    let from = expand_tr_set(set1);
    let to = expand_tr_set(set2);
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

