//! Парсер стратегий из general*.bat (порт core/strategies.py).
//!
//! Баты не запускаются. Из каждого файла извлекается командная строка
//! winws.exe, раскрываются переменные %BIN%, %LISTS%, %GameFilterTCP%,
//! %YoutubeWSOptions% и т.д., после чего строка разбирается на аргументы
//! функцией Windows CommandLineToArgvW (как это делает CRT).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

#[derive(Clone, Debug)]
pub struct Strategy {
    /// Имя без .bat — для UI.
    pub name: String,
    /// Полное имя файла — ключ в config.json.
    pub key: String,
    pub source: PathBuf,
    pub args: Vec<String>,
    pub exe_name: String,
    pub warnings: Vec<String>,
    pub validation_errors: Vec<String>,
}

impl Strategy {
    pub fn valid(&self) -> bool {
        self.validation_errors.is_empty()
    }

    pub fn preview(&self) -> String {
        self.args.join(" ")
    }
}

fn re_winws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)winws2?\.exe").unwrap())
}

fn re_var() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%([A-Za-z_][A-Za-z0-9_]*)%").unwrap())
}

fn re_unresolved() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%.+?%").unwrap())
}

fn re_natural() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+)").unwrap())
}

// ------------------------------------------------------------------ encoding

fn cp1251(data: &[u8]) -> String {
    const SPECIAL: [char; 64] = [
        '\u{0402}', '\u{0403}', '\u{201A}', '\u{0453}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{20AC}', '\u{2030}', '\u{0409}', '\u{2039}', '\u{040A}', '\u{040C}',
        '\u{040B}', '\u{040F}', '\u{0452}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{FFFD}', '\u{2122}', '\u{0459}', '\u{203A}',
        '\u{045A}', '\u{045C}', '\u{045B}', '\u{045F}', '\u{00A0}', '\u{040E}', '\u{045E}',
        '\u{0408}', '\u{00A4}', '\u{0490}', '\u{00A6}', '\u{00A7}', '\u{0401}', '\u{00A9}',
        '\u{0404}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{0407}', '\u{00B0}',
        '\u{00B1}', '\u{0406}', '\u{0456}', '\u{0491}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
        '\u{0451}', '\u{2116}', '\u{0454}', '\u{00BB}', '\u{0458}', '\u{0405}', '\u{0455}',
        '\u{0457}',
    ];
    data.iter()
        .map(|&b| match b {
            0x00..=0x7F => b as char,
            0x80..=0xBF => SPECIAL[(b - 0x80) as usize],
            _ => char::from_u32(0x0410 + (b as u32 - 0xC0)).unwrap_or('\u{FFFD}'),
        })
        .collect()
}

fn decode(data: &[u8]) -> String {
    let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    if let Ok(text) = std::str::from_utf8(data) {
        return text.to_string();
    }
    cp1251(data)
}

// ------------------------------------------------------------------ bat parse

/// Склеивает строки, заканчивающиеся символом ^ (перенос в cmd).
fn logical_lines(text: &str) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut buffer: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("::") {
            continue;
        }
        let mut buf = match buffer.take() {
            Some(b) => format!("{} {}", b, line),
            None => line.to_string(),
        };
        if buf.ends_with('^') && !buf.ends_with("^^") {
            buf.pop();
            buf.push(' ');
            buffer = Some(buf);
            continue;
        }
        result.push(buf);
    }
    if let Some(b) = buffer {
        result.push(b);
    }
    result
}

/// Разбор командной строки как CommandLineToArgvW (правила CRT).
fn split_windows_args(command: &str) -> Vec<String> {
    #[link(name = "shell32")]
    extern "system" {
        fn CommandLineToArgvW(lp_cmd_line: *const u16, p_num_args: *mut i32) -> *mut *mut u16;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut argc: i32 = 0;
        let argv = CommandLineToArgvW(wide.as_ptr(), &mut argc);
        if argv.is_null() {
            return fallback_split(command);
        }
        let mut out = Vec::with_capacity(argc.max(0) as usize);
        for i in 0..argc as isize {
            let ptr = *argv.offset(i);
            if ptr.is_null() {
                continue;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            out.push(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)));
        }
        LocalFree(argv as *mut core::ffi::c_void);
        out
    }
}

fn fallback_split(command: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in command.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

// ------------------------------------------------------------- bat variables

fn load_game_filter(root: &Path) -> (String, String) {
    let flag = root.join("utils").join("game_filter.enabled");
    let default = ("12".to_string(), "12".to_string());
    if !flag.is_file() {
        return default;
    }
    let Ok(data) = std::fs::read(&flag) else {
        return default;
    };
    let text = decode(&data);
    let mut ranges: HashMap<String, String> = HashMap::new();
    let mut mode = String::from("disabled");
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_lowercase();
        let value = v.trim().replace(' ', "");
        if key == "mode" {
            mode = value.to_lowercase();
        } else if key == "tcp" || key == "udp" {
            ranges.insert(key, value);
        }
    }

    fn valid(value: Option<&String>) -> bool {
        let Some(value) = value else {
            return false;
        };
        if value.is_empty() {
            return false;
        }
        for item in value.split(',') {
            if item.is_empty() {
                return false;
            }
            let mut nums: Vec<i64> = Vec::new();
            for part in item.splitn(2, '-') {
                if part.is_empty() {
                    continue;
                }
                match part.parse::<i64>() {
                    Ok(n) => nums.push(n),
                    Err(_) => return false,
                }
            }
            if nums.is_empty() || nums.iter().any(|&n| !(1..=65535).contains(&n)) {
                return false;
            }
        }
        true
    }

    let tcp = if (mode == "all" || mode == "tcp") && valid(ranges.get("tcp")) {
        ranges["tcp"].clone()
    } else {
        default.0
    };
    let udp = if (mode == "all" || mode == "udp") && valid(ranges.get("udp")) {
        ranges["udp"].clone()
    } else {
        default.1
    };
    (tcp, udp)
}

/// Параметры YouTube WS из utils/youtube_ws.enabled (как в service.bat).
fn youtube_ws(root: &Path) -> (String, String) {
    let path = root.join("utils").join("youtube_ws.enabled");
    let mut mode = String::new();
    if path.is_file() {
        if let Ok(data) = std::fs::read(&path) {
            let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&data);
            let text = String::from_utf8_lossy(data);
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    if k.trim().to_lowercase() == "mode" {
                        mode = v.trim().to_lowercase();
                        break;
                    }
                }
            }
        }
    }
    // service.bat при отсутствии файла включает ws-disorder по умолчанию.
    if !path.is_file() || mode.is_empty() || mode == "auto" {
        mode = "ws-disorder".to_string();
    }
    let selected = match mode.as_str() {
        "ws-fake" => {
            "--lua-desync=fake:blob=gz:tcp_seq=-10000:tcp_ack=-66000:ip_id=zero:repeats=5 --lua-desync=multidisorder:pos=1,midsld:ip_id=zero"
        }
        "ws-disorder" => "--lua-desync=multidisorder:pos=1,midsld-1:ip_id=zero",
        "ws-disorder2" => {
            "--lua-desync=multidisorder:pos=1,sld+2,midsld+2,endhost-3:ip_id=zero"
        }
        _ => return (String::new(), String::new()),
    };
    let lua = root.join("lua");
    let mut options = format!(
        "--wf-tcp-empty=1 --ipcache-hostname=1 --lua-init=@\"{}\" --lua-init=@\"{}\"",
        lua.join("wssize-compensate.lua").display(),
        lua.join("wssize-retry.lua").display()
    );
    if mode == "ws-fake" {
        options.push_str(" --blob=gz:0x00000000");
    }
    let profile = format!(
        "--name=GooglevideoWS --filter-tcp=443 --hostlist-domains=googlevideo.com \
--payload=all --in-range=-s1 --lua-desync=wssize_first_retry \
--lua-desync=wssize_compensate --in-range=x \
--lua-desync=wssize:wsize=1:scale=1 --payload=tls_client_hello \
{} --new",
        selected
    );
    (options, profile)
}

fn dir_with_sep(path: &Path) -> String {
    let mut s = path.display().to_string();
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

fn expand(text: &str, root: &Path) -> (String, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let (tcp, udp) = load_game_filter(root);
    let (ws_options, ws_profile) = youtube_ws(root);
    let values: Vec<(&str, String)> = vec![
        ("BIN", dir_with_sep(&root.join("bin"))),
        ("LISTS", dir_with_sep(&root.join("lists"))),
        ("LUA", dir_with_sep(&root.join("lua"))),
        ("GameFilterTCP", tcp.clone()),
        ("GameFilterUDP", udp),
        ("GameFilter", tcp),
        ("YoutubeWSOptions", ws_options),
        ("YoutubeWSProfile", ws_profile),
        ("ROOT", dir_with_sep(root)),
    ];
    let text = text.replace("%~dp0", &dir_with_sep(root));
    let expanded = re_var()
        .replace_all(&text, |caps: &regex::Captures| {
            let name = &caps[1];
            match values.iter().find(|(k, _)| *k == name) {
                Some((_, v)) => v.clone(),
                None => {
                    warnings.push(format!("неизвестная переменная %{}%", name));
                    String::new()
                }
            }
        })
        .into_owned();
    (expanded, warnings)
}

fn extract_command(text: &str) -> Option<(String, String)> {
    for line in logical_lines(text) {
        let lowered = line.to_lowercase();
        let Some(m) = re_winws().find(&line) else {
            continue;
        };
        if lowered.starts_with("echo") || lowered.starts_with("rem ") {
            continue;
        }
        return Some((line[m.end()..].to_string(), m.as_str().to_lowercase()));
    }
    None
}

fn validate_strategy(args: &[String], root: &Path, exe_name: &str) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let executable = root.join("bin").join(exe_name);
    if !executable.is_file() {
        errors.push(format!("нет файла {}", executable.display()));
    }
    for arg in args {
        let lowered = arg.to_lowercase();
        if lowered.starts_with("--lua-init=") {
            let value = arg
                .split_once('=')
                .map(|(_, v)| v)
                .unwrap_or("")
                .trim_start_matches('@')
                .trim_matches('"');
            let looks_like_file = value.to_lowercase().ends_with(".lua")
                || value.contains('\\')
                || value.contains('/');
            if looks_like_file && !value.is_empty() && !Path::new(value).is_file() {
                errors.push(format!("нет Lua-файла: {}", value));
            }
            continue;
        }
        if !(lowered.starts_with("--dpi-desync-fake-") || lowered.starts_with("--dpi-desync-split-"))
        {
            continue;
        }
        let Some((_, v)) = arg.split_once('=') else {
            continue;
        };
        let value = v.trim_matches('"');
        if value.is_empty() || value.to_lowercase().starts_with("0x") {
            continue;
        }
        if !(value.contains('\\') || value.contains('/') || value.contains(':')) {
            continue;
        }
        if !Path::new(value).is_file() {
            errors.push(format!("нет файла: {}", value));
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for e in errors {
        if !unique.contains(&e) {
            unique.push(e);
        }
    }
    unique
}

pub fn parse_strategy_file(path: &Path, root: &Path) -> Option<Strategy> {
    let data = std::fs::read(path).ok()?;
    let text = decode(&data);
    let (mut command, exe_name) = extract_command(&text)?;

    // После "winws.exe" остаётся закрывающая кавычка пути к exe: "%BIN%winws.exe"
    command = command.trim_start().to_string();
    if let Some(rest) = command.strip_prefix('"') {
        command = rest.trim_start().to_string();
    }

    let (expanded, mut warnings) = expand(&command, root);
    let args: Vec<String> = split_windows_args(&expanded)
        .into_iter()
        .filter(|a| !a.is_empty() && a != "^")
        .filter(|a| !matches!(a.to_lowercase().as_str(), "/min" | "start"))
        .collect();

    let mut cleaned: Vec<String> = Vec::new();
    for arg in args {
        if re_unresolved().is_match(&arg) {
            warnings.push(format!("пропущен аргумент с неизвестной переменной: {}", arg));
            continue;
        }
        cleaned.push(arg);
    }

    if !cleaned
        .iter()
        .any(|a| a.to_lowercase().starts_with("--wf-tcp") || a.to_lowercase().starts_with("--wf-udp"))
    {
        warnings.push("в командной строке нет --wf-tcp/--wf-udp".to_string());
    }
    if !cleaned.iter().any(|a| a.starts_with("--filter")) {
        warnings.push("в командной строке нет фильтров --filter-*".to_string());
    }
    if cleaned.is_empty() {
        return None;
    }

    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = path
        .file_stem()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| filename.clone());
    let validation_errors = validate_strategy(&cleaned, root, &exe_name);

    let mut unique_warnings: Vec<String> = Vec::new();
    for w in warnings {
        if !unique_warnings.contains(&w) {
            unique_warnings.push(w);
        }
    }

    Some(Strategy {
        name,
        key: filename,
        source: path.to_path_buf(),
        args: cleaned,
        exe_name,
        warnings: unique_warnings,
        validation_errors,
    })
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum NatPart {
    Text(String),
    Num(u64),
}

fn natural_key(name: &str) -> Vec<NatPart> {
    let lowered = name.to_lowercase();
    let mut parts = Vec::new();
    for (i, chunk) in re_natural().split(&lowered).enumerate() {
        if i % 2 == 0 {
            parts.push(NatPart::Text(chunk.to_string()));
        } else {
            parts.push(NatPart::Num(chunk.parse().unwrap_or(0)));
        }
    }
    parts
}

/// Возвращает (стратегии, предупреждения).
pub fn scan_strategies(root: &Path) -> (Vec<Strategy>, Vec<String>) {
    let mut strategies: Vec<Strategy> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) => {
            return (
                Vec::new(),
                vec![format!("не удалось прочитать папку {}: {}", root.display(), e)],
            );
        }
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            if !p.is_file() {
                return false;
            }
            let n = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            n.starts_with("general") && n.ends_with(".bat")
        })
        .collect();
    files.sort_by(|a, b| {
        natural_key(&a.file_name().unwrap_or_default().to_string_lossy())
            .cmp(&natural_key(&b.file_name().unwrap_or_default().to_string_lossy()))
    });

    for path in files {
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        match parse_strategy_file(&path, root) {
            Some(strategy) => {
                for w in &strategy.warnings {
                    warnings.push(format!("{}: {}", filename, w));
                }
                strategies.push(strategy);
            }
            None => warnings.push(format!("{}: не найдена команда winws.exe", filename)),
        }
    }
    if strategies.is_empty() {
        warnings.push("не найдено ни одной usable-стратегии general*.bat".to_string());
    }
    (strategies, warnings)
}

/// Пишет режим YouTube WS в utils/youtube_ws.enabled.
/// «auto» превращается в ws-disorder (поведение service.bat).
pub fn set_youtube_ws(root: &Path, mode: &str) -> Option<String> {
    let mut normalized = mode.trim().to_lowercase();
    if normalized.is_empty() {
        normalized = "auto".to_string();
    }
    if !["auto", "disabled", "ws-fake", "ws-disorder", "ws-disorder2"]
        .contains(&normalized.as_str())
    {
        normalized = "auto".to_string();
    }
    if normalized == "auto" {
        normalized = "ws-disorder".to_string();
    }
    let path = root.join("utils").join("youtube_ws.enabled");
    let text = format!("mode={}\n", normalized);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == text {
            return None;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, text.as_bytes()) {
        Ok(()) => Some(format!("YouTube WS: режим {}", normalized)),
        Err(e) => Some(format!("YouTube WS: ошибка записи: {}", e)),
    }
}
