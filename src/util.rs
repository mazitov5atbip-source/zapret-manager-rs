//! Вспомогательные файловые функции: копирование, zip, SHA-256, временные папки.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

pub fn now_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

pub fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

pub fn unique_temp_dir(prefix: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "zm-{}-{}-{}",
        prefix,
        std::process::id(),
        chrono::Local::now().format("%Y%m%d%H%M%S%3f")
    ));
    let _ = fs::create_dir_all(&base);
    base
}

pub fn remove_dir_quiet(path: &Path) {
    let _ = fs::remove_dir_all(path);
    if path.exists() {
        std::thread::sleep(Duration::from_millis(300));
        let _ = fs::remove_dir_all(path);
    }
}

pub fn zip_extract(archive: &Path, dest: &Path) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| format!("не открыть архив: {}", e))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("не zip-архив: {}", e))?;
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(name);
        if entry.is_dir() {
            let _ = fs::create_dir_all(&out);
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut f = fs::File::create(&out).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut f).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn file_starts_with(path: &Path, magic: &[u8]) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; magic.len()];
    if f.read_exact(&mut buf).is_err() {
        return false;
    }
    buf == magic
}

/// Сравнение файлов по содержимому (как в updater.py).
pub fn files_equal(left: &Path, right: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::metadata(left), fs::metadata(right)) else {
        return false;
    };
    if a.len() != b.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(left), fs::File::open(right)) else {
        return false;
    };
    let (mut ba, mut bb) = (vec![0u8; 128 * 1024], vec![0u8; 128 * 1024]);
    loop {
        let na = match fa.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        let nb = match fb.read(&mut bb) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

/// Рекурсивный поиск файла по имени (без учёта регистра).
pub fn find_file_recursive(root: &Path, names: &[&str], max_depth: usize) -> Option<PathBuf> {
    fn walk(dir: &Path, names: &[&str], depth: usize, max_depth: usize) -> Option<PathBuf> {
        let rd = fs::read_dir(dir).ok()?;
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                subdirs.push(path);
            } else if file_type.is_file() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                    return Some(path);
                }
            }
        }
        if depth < max_depth {
            for sub in subdirs {
                if let Some(found) = walk(&sub, names, depth + 1, max_depth) {
                    return Some(found);
                }
            }
        }
        None
    }
    if !root.is_dir() {
        return None;
    }
    walk(root, names, 0, max_depth)
}

pub fn read_text_lossy(path: &Path) -> String {
    match fs::read(path) {
        Ok(data) => {
            let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&data);
            String::from_utf8_lossy(data).into_owned()
        }
        Err(_) => String::new(),
    }
}

pub fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text.as_bytes())
}

/// Запись файла в zip-архив (для диагностики).
#[allow(dead_code)]
pub fn zip_write_bytes<W: Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    name: &str,
    data: &[u8],
) -> Result<(), String> {
    let opts = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer
        .start_file(name, opts)
        .map_err(|e| e.to_string())?;
    writer.write_all(data).map_err(|e| e.to_string())?;
    Ok(())
}
