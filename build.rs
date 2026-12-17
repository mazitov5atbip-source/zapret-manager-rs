//! Встраивание иконки и версии exe в ресурсы Windows (windres из MinGW).
//! Ресурсы собираются во временной ASCII-папке (OUT_DIR), потому что windres
//! некорректно обрабатывает кириллицу и пробелы в пути проекта.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let out_dir = match std::env::var("OUT_DIR") {
        Ok(v) => PathBuf::from(v),
        Err(_) => return,
    };
    let res_dir = out_dir.join("winres");
    if std::fs::create_dir_all(&res_dir).is_err() {
        return;
    }
    if std::fs::copy("assets/app.ico", res_dir.join("app.ico")).is_err() {
        eprintln!("winres: не удалось скопировать assets/app.ico");
        return;
    }

    let mut parts: Vec<String> = version
        .split('.')
        .map(|s| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .filter(|s| !s.is_empty())
        .collect();
    while parts.len() < 4 {
        parts.push("0".to_string());
    }
    let file_ver = format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3]);
    let rc = format!(
        "1 ICON \"app.ico\"\n\
1 VERSIONINFO\n\
FILEVERSION {fv}\n\
PRODUCTVERSION {fv}\n\
FILEOS 0x40004\n\
FILETYPE 0x1\n\
BEGIN\n\
  BLOCK \"StringFileInfo\"\n\
  BEGIN\n\
    BLOCK \"040904b0\"\n\
    BEGIN\n\
      VALUE \"CompanyName\", \"Flowseal\\0\"\n\
      VALUE \"FileDescription\", \"Zapret Manager RS - zapret strategy manager\\0\"\n\
      VALUE \"FileVersion\", \"{ver}\\0\"\n\
      VALUE \"InternalName\", \"ZapretManagerRS\\0\"\n\
      VALUE \"OriginalFilename\", \"ZapretManagerRS.exe\\0\"\n\
      VALUE \"ProductName\", \"Zapret Manager RS\\0\"\n\
      VALUE \"ProductVersion\", \"{ver}\\0\"\n\
    END\n\
  END\n\
  BLOCK \"VarFileInfo\"\n\
  BEGIN\n\
    VALUE \"Translation\", 0x409, 1200\n\
  END\n\
END\n",
        fv = file_ver,
        ver = version
    );
    if std::fs::write(res_dir.join("app.rc"), rc).is_err() {
        return;
    }
    let obj = res_dir.join("app.res.o");
    let status = Command::new("windres")
        .current_dir(&res_dir)
        .args(["--input", "app.rc", "--output-format=coff", "--output", "app.res.o"])
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", obj.display());
        }
        ok => {
            // Не валим сборку: exe просто останется без встроенной иконки/версии.
            eprintln!("winres: windres не сработал ({:?}), ресурсы exe не встроены", ok);
        }
    }
}
