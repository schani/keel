mod ast;
mod checker;
mod codegen;
mod fmt;
mod parser;
mod token;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

fn find_keel_home() -> PathBuf {
    if let Ok(env_home) = std::env::var("KEEL_HOME") {
        let p = PathBuf::from(env_home);
        if p.join("runtime").is_dir() {
            return p;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = cwd.as_path();
        loop {
            if cur.join("runtime").is_dir() && cur.join("std").is_dir() {
                return cur.to_path_buf();
            }
            match cur.parent() {
                Some(p) => cur = p,
                None => break,
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe.parent().and_then(|d| d.parent()) {
            if p.join("runtime").is_dir() {
                return p.to_path_buf();
            }
        }
    }
    PathBuf::from(".")
}

fn ensure_runtime_lib(keel_home: &Path) -> Result<PathBuf, String> {
    let build_dir = keel_home.join("build");
    let lib_path = build_dir.join("libkeel_rt.a");
    if lib_path.exists() {
        return Ok(lib_path);
    }
    std::fs::create_dir_all(&build_dir).map_err(|e| e.to_string())?;
    let rt_c = keel_home.join("runtime/keel_rt.c");
    let rt_s = keel_home.join("runtime/keel_ctx_arm64.S");
    let rt_o = build_dir.join("keel_rt.o");
    let ctx_o = build_dir.join("keel_ctx_arm64.o");

    let s1 = Command::new("clang")
        .args(["-O2", "-c", rt_c.to_str().unwrap(), "-o", rt_o.to_str().unwrap()])
        .status()
        .map_err(|e| format!("failed to run clang: {}", e))?;
    if !s1.success() {
        return Err("failed to compile keel_rt.c".to_string());
    }
    let s2 = Command::new("clang")
        .args(["-c", rt_s.to_str().unwrap(), "-o", ctx_o.to_str().unwrap()])
        .status()
        .map_err(|e| format!("failed to run clang: {}", e))?;
    if !s2.success() {
        return Err("failed to compile keel_ctx_arm64.S".to_string());
    }
    let s3 = Command::new("ar")
        .args(["rcs", lib_path.to_str().unwrap(), rt_o.to_str().unwrap(), ctx_o.to_str().unwrap()])
        .status()
        .map_err(|e| format!("failed to run ar: {}", e))?;
    if !s3.success() {
        return Err("failed to archive libkeel_rt.a".to_string());
    }
    Ok(lib_path)
}

fn compile_target(
    entry: &Path,
    out_bin: &Path,
    release: bool,
    test_mode: bool,
    emit_c_only: Option<&Path>,
) -> Result<(), String> {
    let t0 = Instant::now();
    let keel_home = find_keel_home();
    let prog = checker::load_and_check(entry, &keel_home)?;
    let c_src = codegen::generate_c(&prog, test_mode)?;

    if let Some(c_out) = emit_c_only {
        if let Some(p) = c_out.parent() {
            if !p.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(p);
            }
        }
        std::fs::write(c_out, &c_src).map_err(|e| format!("write C failed: {}", e))?;
        return Ok(());
    }

    let rt_lib = ensure_runtime_lib(&keel_home)?;
    let rt_inc = keel_home.join("runtime");

    if let Some(p) = out_bin.parent() {
        if !p.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(p);
        }
    }

    let tmp_c = out_bin.with_extension("keel.c");
    std::fs::write(&tmp_c, &c_src).map_err(|e| format!("failed to write temp C: {}", e))?;

    let mut cmd = Command::new("clang");
    cmd.arg("-std=c11");
    if release {
        cmd.arg("-O3");
    } else {
        cmd.arg("-O0");
    }
    cmd.arg("-Wno-unused-function")
        .arg("-Wno-unused-variable")
        .arg("-Wno-unused-parameter")
        .arg("-Wno-parentheses-equality")
        .arg("-I")
        .arg(&rt_inc)
        .arg(&tmp_c)
        .arg(&rt_lib)
        .arg("-lsqlite3")
        .arg("-lpthread")
        .arg("-lm")
        .arg("-o")
        .arg(out_bin);

    let out = cmd.output().map_err(|e| format!("failed to invoke clang: {}", e))?;
    let _ = std::fs::remove_file(&tmp_c);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let debug_c = out_bin.with_extension("debug.c");
        let _ = std::fs::write(&debug_c, &c_src);
        return Err(format!(
            "clang failed (generated C saved to {}):\n{}",
            debug_c.display(),
            stderr
        ));
    }

    let elapsed = t0.elapsed().as_millis();
    if !test_mode {
        eprintln!(
            "keel0: compiled {} -> {} in {} ms ({})",
            entry.display(),
            out_bin.display(),
            elapsed,
            if release { "release" } else { "dev" }
        );
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: keel0 <build|run|test|emit-c|fmt|codegen|version> [options] <file.keel>");
        std::process::exit(1);
    }

    match args[1].as_str() {
        "version" | "--version" | "-v" => {
            println!("keel 0.1.0 (stage0 bootstrap)");
        }
        "build" => {
            let mut release = false;
            let mut out_path: Option<PathBuf> = None;
            let mut file: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--release" | "-r" => release = true,
                    "-o" => {
                        i += 1;
                        if i < args.len() {
                            out_path = Some(PathBuf::from(&args[i]));
                        }
                    }
                    other => file = Some(PathBuf::from(other)),
                }
                i += 1;
            }
            let entry = file.unwrap_or_else(|| PathBuf::from("main.keel"));
            let out_bin = out_path.unwrap_or_else(|| entry.with_extension(""));
            if let Err(e) = compile_target(&entry, &out_bin, release, false, None) {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
        }
        "emit-c" => {
            let mut out_path: Option<PathBuf> = None;
            let mut file: Option<PathBuf> = None;
            let mut test_mode = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--test" => test_mode = true,
                    "-o" => {
                        i += 1;
                        if i < args.len() {
                            out_path = Some(PathBuf::from(&args[i]));
                        }
                    }
                    other => file = Some(PathBuf::from(other)),
                }
                i += 1;
            }
            let entry = file.unwrap_or_else(|| PathBuf::from("main.keel"));
            let c_out = out_path.unwrap_or_else(|| entry.with_extension("c"));
            if let Err(e) = compile_target(&entry, &c_out, false, test_mode, Some(&c_out)) {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
        }
        "run" => {
            let mut release = false;
            let mut file: Option<PathBuf> = None;
            let mut passthrough: Vec<String> = Vec::new();
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--" {
                    passthrough.extend_from_slice(&args[i + 1..]);
                    break;
                }
                match args[i].as_str() {
                    "--release" | "-r" => release = true,
                    other if file.is_none() => file = Some(PathBuf::from(other)),
                    other => passthrough.push(other.to_string()),
                }
                i += 1;
            }
            let entry = file.unwrap_or_else(|| PathBuf::from("main.keel"));
            let tmp_bin = PathBuf::from(format!("/tmp/keel_run_{}", std::process::id()));
            if let Err(e) = compile_target(&entry, &tmp_bin, release, false, None) {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
            let status = Command::new(&tmp_bin)
                .args(&passthrough)
                .status()
                .unwrap_or_else(|e| {
                    eprintln!("failed to run binary: {}", e);
                    std::process::exit(1);
                });
            let _ = std::fs::remove_file(&tmp_bin);
            std::process::exit(status.code().unwrap_or(1));
        }
        "test" => {
            let entry = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("main.keel"));
            let tmp_bin = PathBuf::from(format!("/tmp/keel_test_{}", std::process::id()));
            if let Err(e) = compile_target(&entry, &tmp_bin, false, true, None) {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
            let status = Command::new(&tmp_bin).status().unwrap_or_else(|e| {
                eprintln!("failed to run test binary: {}", e);
                std::process::exit(1);
            });
            let _ = std::fs::remove_file(&tmp_bin);
            std::process::exit(status.code().unwrap_or(1));
        }
        "fmt" => {
            let entry = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("main.keel"));
            let src = std::fs::read_to_string(&entry).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {}", entry.display(), e);
                std::process::exit(1);
            });
            let formatted = fmt::format_source(&src);
            std::fs::write(&entry, formatted).unwrap_or_else(|e| {
                eprintln!("failed to write {}: {}", entry.display(), e);
                std::process::exit(1);
            });
        }
        "codegen" => {
            let mut file: Option<PathBuf> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--ts" => {}
                    "-o" => {
                        i += 1;
                        if i < args.len() {
                            out_path = Some(PathBuf::from(&args[i]));
                        }
                    }
                    other => file = Some(PathBuf::from(other)),
                }
                i += 1;
            }
            let entry = file.unwrap_or_else(|| PathBuf::from("main.keel"));
            let keel_home = find_keel_home();
            match checker::load_and_check(&entry, &keel_home) {
                Ok(prog) => {
                    let ts = codegen::generate_ts_sdk(&prog);
                    if let Some(op) = out_path {
                        std::fs::write(&op, &ts).expect("write ts failed");
                        eprintln!("keel0: wrote TypeScript SDK -> {}", op.display());
                    } else {
                        print!("{}", ts);
                    }
                }
                Err(e) => {
                    eprintln!("error: {}", e);
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!("unknown subcommand '{}'", other);
            std::process::exit(1);
        }
    }
}
