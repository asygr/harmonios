use super::builtins::run_single_command;
use super::{poll, read, write, PollFd, DARWIN_TERMIOS_SIZE, POLLIN};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

// ============================================================================
// Authentic iOS Darwin Virtual Filesystem & Interactive Zsh-Style Shell
// ============================================================================

pub(super) fn write_all_fd(fd: i32, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { write(fd, data.as_ptr(), data.len()) };
        if n <= 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

fn write_crlf(fd: i32, text: &str) -> bool {
    let mut out = Vec::with_capacity(text.len() + 16);
    for b in text.bytes() {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
    write_all_fd(fd, &out)
}

pub(super) fn format_darwin_login_time() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Civil date from Unix epoch (UTC+8 fallback or UTC)
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    let wday = ((days + 4).rem_euclid(7)) as usize;
    let wdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    // Howard Hinnant's civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as usize;
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:2} {:02}:{:02}:{:02}",
        wdays[wday],
        months[(m - 1).min(11)],
        d,
        hh,
        mm,
        ss
    )
}

pub(super) struct DarwinFs {
    pub(super) data_root: PathBuf,
    sysroot: PathBuf,
}

impl DarwinFs {
    pub(super) fn detect() -> Self {
        let data_root = if Path::new("/data/storage/el2/base/files").is_dir() {
            PathBuf::from("/data/storage/el2/base/files")
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
        };
        let ios_root_cfg = crate::darwin::vpm_proc::ios_root();
        let sysroot = if !ios_root_cfg.is_empty() && Path::new(&ios_root_cfg).is_dir() {
            PathBuf::from(ios_root_cfg)
        } else {
            let ios_root = data_root.join("ios-root");
            let legacy = data_root.join("sysroot");
            if ios_root.is_dir() {
                ios_root
            } else if legacy.is_dir() {
                legacy
            } else {
                data_root.clone()
            }
        };
        Self { data_root, sysroot }
    }

    pub(super) fn normalize_virtual(cwd: &str, input: &str, home: &str) -> String {
        let expanded = if input == "~" {
            home.to_string()
        } else if let Some(rest) = input.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else if input.starts_with('/') {
            input.to_string()
        } else if cwd == "/" {
            format!("/{input}")
        } else {
            format!("{cwd}/{input}")
        };
        let mut stack: Vec<String> = Vec::new();
        for comp in Path::new(&expanded).components() {
            match comp {
                Component::RootDir => stack.clear(),
                Component::CurDir => {}
                Component::ParentDir => {
                    stack.pop();
                }
                Component::Normal(seg) => stack.push(seg.to_string_lossy().into_owned()),
                Component::Prefix(_) => {}
            }
        }
        if stack.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", stack.join("/"))
        }
    }

    pub(super) fn to_host(&self, vpath: &str) -> Option<PathBuf> {
        let p = vpath.strip_prefix("/private").unwrap_or(vpath);
        if p == "/var/mobile" {
            return Some(self.data_root.clone());
        }
        if let Some(rest) = p.strip_prefix("/var/mobile/") {
            return Some(self.data_root.join(rest));
        }
        if p == "/tmp" {
            let tmp = self.data_root.join("tmp");
            let _ = std::fs::create_dir_all(&tmp);
            return Some(tmp);
        }
        if let Some(rest) = p.strip_prefix("/tmp/") {
            let tmp = self.data_root.join("tmp");
            let _ = std::fs::create_dir_all(&tmp);
            return Some(tmp.join(rest));
        }
        if let Some(rest) = p.strip_prefix('/') {
            let candidate = self.sysroot.join(rest);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        let direct = PathBuf::from(vpath);
        if direct.exists() {
            return Some(direct);
        }
        None
    }

    pub(super) fn is_virtual_dir(&self, vpath: &str) -> bool {
        matches!(
            vpath,
            "/" | "/var"
                | "/private"
                | "/private/var"
                | "/var/mobile"
                | "/private/var/mobile"
                | "/dev"
                | "/tmp"
                | "/System"
                | "/usr"
                | "/Applications"
        ) || self.to_host(vpath).is_some_and(|p| p.is_dir())
    }

    pub(super) fn list_virtual_dir(&self, vpath: &str) -> Result<Vec<(String, bool, u64)>, String> {
        let mut entries: BTreeMap<String, (bool, u64)> = BTreeMap::new();
        match vpath {
            "/" => {
                for name in ["Applications", "Library", "System", "dev", "private", "tmp", "usr", "var"] {
                    entries.insert(name.into(), (true, 64));
                }
            }
            "/var" | "/private/var" => {
                entries.insert("mobile".into(), (true, 64));
                entries.insert("tmp".into(), (true, 64));
            }
            "/private" => {
                entries.insert("var".into(), (true, 64));
                entries.insert("tmp".into(), (true, 64));
            }
            "/dev" => {
                for name in ["null", "ptmx", "random", "ttys000", "urandom", "zero"] {
                    entries.insert(name.into(), (false, 0));
                }
            }
            _ => {}
        }
        if let Some(host) = self.to_host(vpath) {
            if host.is_dir() {
                if let Ok(rd) = std::fs::read_dir(&host) {
                    for ent in rd.flatten() {
                        let name = ent.file_name().to_string_lossy().into_owned();
                        if name == ".hm_sys" {
                            continue;
                        }
                        let meta = ent.metadata().ok();
                        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        entries.insert(name, (is_dir, len));
                    }
                }
            } else if entries.is_empty() {
                return Err(format!("Not a directory: {vpath}"));
            }
        } else if entries.is_empty() {
            return Err(format!("No such file or directory: {vpath}"));
        }
        Ok(entries
            .into_iter()
            .map(|(k, (is_dir, len))| (k, is_dir, len))
            .collect())
    }
}

pub(super) const SHELL_BUILTINS: &[&str] = &[
    "base64", "basename", "cat", "cd", "clear", "cp", "cut", "date", "df", "dirname", "echo", "env", "exit",
    "export", "false", "file", "find", "flight", "free", "grep", "head", "help", "hexdump", "history",
    "hostname", "id", "input", "kill", "killall", "launchctl", "log", "logout", "ls", "mkdir",
    "mv", "open", "pgrep", "pkill", "pmap", "printf", "probe", "ps", "pwd", "reset", "rm", "seq", "simctl",
    "sleep", "sort", "stat", "stty", "sw_vers", "sysctl", "tail", "top", "touch", "tr", "trace", "true",
    "uiopen", "uname", "uniq", "unset", "uptime", "vm_stat", "vmmap", "wc", "which", "whoami",
    "wm", "xcrun",
];

pub(super) struct ShellState {
    pub(super) fs: DarwinFs,
    pub(super) cwd: String,
    pub(super) home: String,
    pub(super) tty_short: String,
    pub(super) pid: u32,
    pub(super) winsize: Arc<Mutex<[u16; 4]>>,
    pub(super) termios: Arc<Mutex<[u8; DARWIN_TERMIOS_SIZE]>>,
    pub(super) env: BTreeMap<String, String>,
    pub(super) history: Vec<String>,
    pub(super) last_status: i32,
}

impl ShellState {
    fn prompt_display_dir(&self) -> String {
        if self.cwd == self.home {
            "~".to_string()
        } else if let Some(rest) = self.cwd.strip_prefix(&format!("{}/", self.home)) {
            format!("~/{rest}")
        } else {
            self.cwd.clone()
        }
    }

    fn format_prompt(&self) -> String {
        let dir = self.prompt_display_dir();
        // OSC 0 window/tab title + classic iOS Darwin zsh prompt: `iPhone:~ mobile% `
        format!("\x1b]0;iPhone: {dir}\x07\x1b[1;32miPhone\x1b[0m:\x1b[1;34m{dir}\x1b[0m mobile% ")
    }

    fn echo_enabled(&self) -> bool {
        let t = self.termios.lock().unwrap_or_else(|e| e.into_inner());
        let lflag = u64::from_le_bytes(t[24..32].try_into().unwrap());
        (lflag & 0x0008) != 0 // Darwin ECHO = 0x8
    }

    fn redraw_line(&self, fd: i32, buf: &[u8], cursor: usize) -> bool {
        let prompt = self.format_prompt();
        let mut seq = Vec::with_capacity(prompt.len() + buf.len() + 32);
        seq.extend_from_slice(b"\r\x1b[K");
        seq.extend_from_slice(prompt.as_bytes());
        seq.extend_from_slice(buf);
        let tail = buf.len().saturating_sub(cursor);
        if tail > 0 {
            seq.extend_from_slice(format!("\x1b[{tail}D").as_bytes());
        }
        write_all_fd(fd, &seq)
    }

    fn tab_complete(&self, line: &mut Vec<u8>, cursor: &mut usize) -> Option<String> {
        let prefix_str = String::from_utf8_lossy(&line[..*cursor]).to_string();
        let token_start = prefix_str
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix_str[token_start..];
        let is_first_word = prefix_str[..token_start].trim().is_empty();

        let mut matches: Vec<String> = Vec::new();
        if is_first_word && !token.contains('/') {
            for &b in SHELL_BUILTINS {
                if b.starts_with(token) {
                    matches.push(b.to_string());
                }
            }
        } else {
            let (dir_part, leaf_prefix) = match token.rfind('/') {
                Some(idx) => (&token[..=idx], &token[idx + 1..]),
                None => ("", token),
            };
            let search_vdir = if dir_part.is_empty() {
                self.cwd.clone()
            } else {
                DarwinFs::normalize_virtual(&self.cwd, dir_part, &self.home)
            };
            if let Ok(entries) = self.fs.list_virtual_dir(&search_vdir) {
                for (name, is_dir, _) in entries {
                    if name.starts_with(leaf_prefix) {
                        let suffix = if is_dir { "/" } else { "" };
                        matches.push(format!("{dir_part}{name}{suffix}"));
                    }
                }
            }
        }

        if matches.is_empty() {
            return None;
        }
        if matches.len() == 1 {
            let completed = &matches[0];
            let rest = completed.strip_prefix(token).unwrap_or("");
            if !rest.is_empty() {
                let mut add = rest.as_bytes().to_vec();
                if !completed.ends_with('/') && is_first_word {
                    add.push(b' ');
                }
                line.splice(*cursor..*cursor, add.iter().copied());
                *cursor += add.len();
            }
            return None;
        }
        Some(matches.join("  "))
    }
}

pub(super) fn run_ios_shell(
    fd: i32,
    pid: u32,
    tty_short: &str,
    winsize: Arc<Mutex<[u16; 4]>>,
    termios: Arc<Mutex<[u8; DARWIN_TERMIOS_SIZE]>>,
    kill: &AtomicBool,
) {
    let fs = DarwinFs::detect();
    let home = "/var/mobile".to_string();
    let mut env = BTreeMap::new();
    env.insert("USER".into(), "mobile".into());
    env.insert("LOGNAME".into(), "mobile".into());
    env.insert("HOME".into(), home.clone());
    env.insert("PWD".into(), home.clone());
    env.insert("SHELL".into(), "/bin/zsh".into());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("LANG".into(), "en_US.UTF-8".into());
    env.insert("LC_ALL".into(), "en_US.UTF-8".into());
    env.insert(
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
    );

    let mut st = ShellState {
        fs,
        cwd: home.clone(),
        home,
        tty_short: tty_short.to_string(),
        pid,
        winsize,
        termios,
        env,
        history: Vec::new(),
        last_status: 0,
    };

    // Authentic iOS `login` banner: `Last login: Tue Dec  8 19:36:47 on ttys000`
    let banner = format!("Last login: {} on {}\n", format_darwin_login_time(), st.tty_short);
    if !write_crlf(fd, &banner) {
        return;
    }
    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
        return;
    }

    let mut line = Vec::<u8>::new();
    let mut cursor = 0usize;
    let mut hist_idx: Option<usize> = None;
    let mut esc_state = 0u8; // 0=normal, 1=ESC, 2=CSI ('[')
    let mut buf = [0u8; 256];
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };

    while !kill.load(Ordering::Acquire) {
        pfd.revents = 0;
        let ready = unsafe { poll(&mut pfd as *mut PollFd, 1, 50) };
        if ready < 0 {
            break;
        }
        if ready == 0 {
            continue;
        }
        let n = unsafe { read(fd, buf.as_mut_ptr(), buf.len()) };
        if n <= 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            if esc_state == 1 {
                if b == b'[' {
                    esc_state = 2;
                } else {
                    esc_state = 0;
                }
                continue;
            }
            if esc_state == 2 {
                esc_state = 0;
                match b {
                    b'A' => {
                        // Up arrow: previous history
                        if !st.history.is_empty() {
                            let next = match hist_idx {
                                None => st.history.len() - 1,
                                Some(0) => 0,
                                Some(i) => i - 1,
                            };
                            hist_idx = Some(next);
                            line = st.history[next].as_bytes().to_vec();
                            cursor = line.len();
                            if !st.redraw_line(fd, &line, cursor) {
                                return;
                            }
                        }
                    }
                    b'B' => {
                        // Down arrow: next history
                        if let Some(i) = hist_idx {
                            if i + 1 < st.history.len() {
                                hist_idx = Some(i + 1);
                                line = st.history[i + 1].as_bytes().to_vec();
                            } else {
                                hist_idx = None;
                                line.clear();
                            }
                            cursor = line.len();
                            if !st.redraw_line(fd, &line, cursor) {
                                return;
                            }
                        }
                    }
                    b'C' => {
                        // Right arrow
                        if cursor < line.len() {
                            cursor += 1;
                            if !write_all_fd(fd, b"\x1b[C") {
                                return;
                            }
                        }
                    }
                    b'D' => {
                        // Left arrow
                        if cursor > 0 {
                            cursor -= 1;
                            if !write_all_fd(fd, b"\x1b[D") {
                                return;
                            }
                        }
                    }
                    b'H' => {
                        cursor = 0;
                        if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                    b'F' => {
                        cursor = line.len();
                        if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                    _ => {}
                }
                continue;
            }

            match b {
                0x1b => {
                    esc_state = 1;
                }
                b'\r' | b'\n' => {
                    if !write_all_fd(fd, b"\r\n") {
                        return;
                    }
                    let cmd = String::from_utf8_lossy(&line).trim().to_string();
                    line.clear();
                    cursor = 0;
                    hist_idx = None;
                    if !cmd.is_empty() {
                        if st.history.last().map(|s| s.as_str()) != Some(cmd.as_str()) {
                            st.history.push(cmd.clone());
                            if st.history.len() > 200 {
                                st.history.remove(0);
                            }
                        }
                        if !run_command_line(fd, &cmd, &mut st) {
                            return;
                        }
                    }
                    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
                        return;
                    }
                }
                b'\t' => {
                    if let Some(options) = st.tab_complete(&mut line, &mut cursor) {
                        let _ = write_crlf(fd, &format!("\n{options}\n"));
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x7f | 0x08 => {
                    if cursor > 0 {
                        cursor -= 1;
                        line.remove(cursor);
                        if st.echo_enabled() && !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                }
                0x01 => {
                    // Ctrl+A
                    cursor = 0;
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x05 => {
                    // Ctrl+E
                    cursor = line.len();
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x0b => {
                    // Ctrl+K
                    line.truncate(cursor);
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x15 => {
                    // Ctrl+U
                    line.drain(..cursor);
                    cursor = 0;
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x17 => {
                    // Ctrl+W: delete previous word
                    while cursor > 0 && line[cursor - 1].is_ascii_whitespace() {
                        cursor -= 1;
                        line.remove(cursor);
                    }
                    while cursor > 0 && !line[cursor - 1].is_ascii_whitespace() {
                        cursor -= 1;
                        line.remove(cursor);
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x03 => {
                    // Ctrl+C
                    line.clear();
                    cursor = 0;
                    hist_idx = None;
                    st.last_status = 130;
                    if !write_all_fd(fd, b"^C\r\n") {
                        return;
                    }
                    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
                        return;
                    }
                }
                0x04 => {
                    // Ctrl+D on empty line
                    if line.is_empty() {
                        let _ = write_crlf(fd, "logout\n\n[Process completed]\n");
                        return;
                    }
                }
                0x0c => {
                    // Ctrl+L
                    if !write_all_fd(fd, b"\x1b[2J\x1b[H") {
                        return;
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x20..=0x7e => {
                    line.insert(cursor, b);
                    cursor += 1;
                    if st.echo_enabled() {
                        if cursor == line.len() {
                            if !write_all_fd(fd, &[b]) {
                                return;
                            }
                        } else if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn expand_vars(s: &str, st: &ShellState) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'?' {
                out.push_str(&st.last_status.to_string());
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'$' {
                out.push_str(&st.pid.to_string());
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let key = &s[start..end];
                if let Some(val) = st.env.get(key) {
                    out.push_str(val);
                }
                i = end;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn split_shell_words(input: &str, st: &ShellState) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(expand_vars(&cur, st));
                    cur.clear();
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(expand_vars(&cur, st));
    }
    words
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum ChainOp {
    Always,
    And,
    Or,
}

fn split_command_chain(line: &str) -> Vec<(ChainOp, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut next_op = ChainOp::Always;
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            cur.push(b as char);
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                cur.push(b as char);
                cur.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            cur.push(b as char);
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            cur.push(b as char);
            cur.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            cur.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            cur.push('"');
            i += 1;
            continue;
        }
        if b == b'#' && (cur.is_empty() || cur.ends_with(char::is_whitespace)) {
            break;
        }
        if b == b';' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::Always;
            i += 1;
            continue;
        }
        if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::And;
            i += 2;
            continue;
        }
        if b == b'|' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::Or;
            i += 2;
            continue;
        }
        cur.push(b as char);
        i += 1;
    }
    let trimmed = cur.trim().to_string();
    if !trimmed.is_empty() {
        out.push((next_op, trimmed));
    }
    out
}

/// Evaluate a command line supporting `;`, `&&`, `||`, `#` comments, pipes (`|`), and `>`/`>>` redirects.
pub(super) fn eval_command_line<F>(line: &str, st: &mut ShellState, mut emit: F) -> bool
where
    F: FnMut(&str),
{
    for (op, part) in split_command_chain(line) {
        match op {
            ChainOp::Always => {}
            ChainOp::And if st.last_status != 0 => continue,
            ChainOp::Or if st.last_status == 0 => continue,
            _ => {}
        }
        let (alive, out) = run_pipeline(&part, st);
        if !out.is_empty() {
            emit(&out);
        }
        if !alive {
            return false;
        }
    }
    true
}

/// Split a command line on `;`, `&&`, and `||`, then run each pipeline (`|`) and optional `>`/`>>` redirect.
fn run_command_line(fd: i32, line: &str, st: &mut ShellState) -> bool {
    eval_command_line(line, st, |out| {
        let _ = write_crlf(fd, out);
    })
}

fn run_pipeline(pipeline: &str, st: &mut ShellState) -> (bool, String) {
    // Handle trailing `>> file` or `> file` redirection on the final stage.
    let mut redir_append = false;
    let mut redir_target: Option<String> = None;
    let pipe_str = if let Some(idx) = pipeline.rfind(">>") {
        redir_append = true;
        redir_target = Some(pipeline[idx + 2..].trim().to_string());
        pipeline[..idx].trim()
    } else if let Some(idx) = pipeline.rfind('>') {
        redir_target = Some(pipeline[idx + 1..].trim().to_string());
        pipeline[..idx].trim()
    } else {
        pipeline
    };

    let stages: Vec<&str> = pipe_str.split('|').map(|s| s.trim()).collect();
    let mut stdin_buf = String::new();
    for stage in stages {
        let args = split_shell_words(stage, st);
        if args.is_empty() {
            continue;
        }
        let (alive, out) = run_single_command(&args, &stdin_buf, st);
        if !alive {
            return (false, out);
        }
        stdin_buf = out;
    }

    if let Some(target_raw) = redir_target {
        let vpath = DarwinFs::normalize_virtual(&st.cwd, &target_raw, &st.home);
        let host = st.fs.to_host(&vpath).unwrap_or_else(|| {
            let rel = vpath
                .strip_prefix("/var/mobile/")
                .unwrap_or(vpath.trim_start_matches('/'));
            st.fs.data_root.join(rel)
        });
        let res = if redir_append {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&host)
                .and_then(|mut f| f.write_all(stdin_buf.as_bytes()))
        } else {
            std::fs::write(&host, stdin_buf.as_bytes())
        };
        if let Err(e) = res {
            st.last_status = 1;
            return (true, format!("zsh: {e}: {target_raw}\n"));
        }
        return (true, String::new());
    }

    (true, stdin_buf)
}

