use crate::ast::*;
use crate::parser::parse_module;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct LoadedProgram {
    pub modules: Vec<LoadedModule>, // topological order, entry module last
    pub entry_idx: usize,
    pub cap_ids: HashMap<String, i32>, // key = "{c_prefix}{cap_name}"
    pub err_kinds: HashMap<String, i32>,
}

#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub id: String,          // e.g. "std_json", "main"
    pub logical_name: String, // e.g. "std.json", "main"
    pub short_name: String,   // e.g. "json", "main"
    pub file: ModuleFile,
    pub c_prefix: String,     // e.g. "m_std_json__"
}

pub fn load_and_check(entry_path: &Path, keel_home: &Path) -> Result<LoadedProgram, String> {
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut visiting: HashSet<PathBuf> = HashSet::new();
    let mut modules: Vec<LoadedModule> = Vec::new();

    let canonical_entry = std::fs::canonicalize(entry_path)
        .map_err(|e| format!("cannot read '{}': {}", entry_path.display(), e))?;
    let entry_dir = canonical_entry
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    load_recursive(
        &canonical_entry,
        &entry_dir,
        keel_home,
        None,
        &mut visited,
        &mut visiting,
        &mut modules,
    )?;

    let entry_idx = modules.len() - 1;

    // Assign deterministic capability IDs for all declared `capability Name: Type` items
    let mut cap_ids: HashMap<String, i32> = HashMap::new();
    let mut next_cap_id = 1i32;

    let mut err_kinds: HashMap<String, i32> = HashMap::new();
    let mut next_err_kind = 100i32;

    for m in &modules {
        for item in &m.file.items {
            match item {
                Item::Capability(c) => {
                    let key = format!("{}{}", m.c_prefix, c.name);
                    if !cap_ids.contains_key(&key) {
                        cap_ids.insert(key, next_cap_id);
                        next_cap_id += 1;
                    }
                }
                Item::Enum(e) => {
                    for v in &e.variants {
                        let key = format!("{}.{}", e.name, v.name);
                        err_kinds.insert(key, next_err_kind);
                        next_err_kind += 1;
                    }
                }
                _ => {}
            }
        }
    }

    let prog = LoadedProgram {
        modules,
        entry_idx,
        cap_ids,
        err_kinds,
    };

    check_program(&prog)?;
    Ok(prog)
}

fn load_recursive(
    file_path: &Path,
    entry_dir: &Path,
    keel_home: &Path,
    forced_logical: Option<String>,
    visited: &mut HashSet<PathBuf>,
    visiting: &mut HashSet<PathBuf>,
    out: &mut Vec<LoadedModule>,
) -> Result<(), String> {
    let canon = std::fs::canonicalize(file_path)
        .map_err(|e| format!("cannot find module '{}': {}", file_path.display(), e))?;
    if visited.contains(&canon) {
        return Ok(());
    }
    if visiting.contains(&canon) {
        return Err(format!("cyclic module import involving '{}'", canon.display()));
    }
    visiting.insert(canon.clone());

    let src = std::fs::read_to_string(&canon)
        .map_err(|e| format!("failed to read '{}': {}", canon.display(), e))?;
    let parsed = parse_module(&src, &canon.to_string_lossy())
        .map_err(|e| format!("{}: {}", canon.display(), e))?;

    let cur_dir = canon.parent().unwrap_or(entry_dir);
    for imp in &parsed.imports {
        let imp_path = resolve_import(&imp.path, cur_dir, entry_dir, keel_home)
            .ok_or_else(|| {
                format!(
                    "{}:{}: cannot resolve import '{}'",
                    canon.display(),
                    imp.line,
                    imp.path.join(".")
                )
            })?;
        let logical = imp.path.join(".");
        load_recursive(
            &imp_path,
            entry_dir,
            keel_home,
            Some(logical),
            visited,
            visiting,
            out,
        )?;
    }

    visiting.remove(&canon);
    visited.insert(canon.clone());

    let logical_name = forced_logical.unwrap_or_else(|| parsed.name.clone());
    let short_name = logical_name
        .split('.')
        .last()
        .unwrap_or(&logical_name)
        .to_string();
    let id = logical_name.replace('.', "_");
    let c_prefix = format!("m_{}__", id);

    out.push(LoadedModule {
        id,
        logical_name,
        short_name,
        file: parsed,
        c_prefix,
    });
    Ok(())
}

fn resolve_import(
    path: &[String],
    cur_dir: &Path,
    entry_dir: &Path,
    keel_home: &Path,
) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    if path[0] == "std" && path.len() >= 2 {
        let mut p = keel_home.join("std");
        for seg in &path[1..path.len() - 1] {
            p = p.join(seg);
        }
        p = p.join(format!("{}.keel", path.last().unwrap()));
        if p.exists() {
            return Some(p);
        }
    }
    for base in &[cur_dir, entry_dir] {
        let mut p = base.to_path_buf();
        for seg in &path[..path.len() - 1] {
            p = p.join(seg);
        }
        p = p.join(format!("{}.keel", path.last().unwrap()));
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn check_program(prog: &LoadedProgram) -> Result<(), String> {
    for m in &prog.modules {
        for item in &m.file.items {
            match item {
                Item::Fn(f) => {
                    check_block(&f.body, &m.file.path, &f.name, !f.err_union.is_empty())?;
                }
                Item::ExternFn(f) if !f.attrs.iter().any(|a| a.name == "unsafe") => {
                    return Err(format!("{}:{}: extern function '{}' requires @unsafe", m.file.path, f.line, f.name));
                }
                Item::Impl(imp) => {
                    for f in &imp.methods {
                        check_block(
                            &f.body,
                            &m.file.path,
                            &format!("{}.{}", imp.target, f.name),
                            !f.err_union.is_empty(),
                        )?;
                    }
                }
                Item::Test(t) => {
                    check_block(&t.body, &m.file.path, &format!("test \"{}\"", t.name), false)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_block(blk: &Block, file: &str, fn_name: &str, is_fallible: bool) -> Result<(), String> {
    for stmt in &blk.stmts {
        match stmt {
            Stmt::Let { value, .. } => check_expr(value, file, fn_name, is_fallible)?,
            Stmt::LetTuple { value, .. } => check_expr(value, file, fn_name, is_fallible)?,
            Stmt::Assign { target, value, .. } => {
                check_expr(target, file, fn_name, is_fallible)?;
                check_expr(value, file, fn_name, is_fallible)?;
            }
            Stmt::Expr(e) => check_expr(e, file, fn_name, is_fallible)?,
            Stmt::Return(Some(e), _) => check_expr(e, file, fn_name, is_fallible)?,
            Stmt::While { cond, body, .. } => {
                check_expr(cond, file, fn_name, is_fallible)?;
                check_block(body, file, fn_name, is_fallible)?;
            }
            Stmt::WhileLet { scrutinee, body, .. } => {
                check_expr(scrutinee, file, fn_name, is_fallible)?;
                check_block(body, file, fn_name, is_fallible)?;
            }
            Stmt::ForRange { start, end, body, .. } => {
                check_expr(start, file, fn_name, is_fallible)?;
                check_expr(end, file, fn_name, is_fallible)?;
                check_block(body, file, fn_name, is_fallible)?;
            }
            Stmt::ForIn { iter, body, .. } => {
                check_expr(iter, file, fn_name, is_fallible)?;
                check_block(body, file, fn_name, is_fallible)?;
            }
            Stmt::Defer { body, .. } => check_expr(body, file, fn_name, is_fallible)?,
            _ => {}
        }
    }
    if let Some(tail) = &blk.tail {
        check_expr(tail, file, fn_name, is_fallible)?;
    }
    Ok(())
}

fn check_expr(expr: &Expr, file: &str, fn_name: &str, is_fallible: bool) -> Result<(), String> {
    match expr {
        Expr::Try { expr: inner, line } => {
            if !is_fallible {
                return Err(format!(
                    "{}:{}: cannot use '?' in non-fallible function '{}' (declare a `! Err` return type)",
                    file, line, fn_name
                ));
            }
            check_expr(inner, file, fn_name, is_fallible)?;
        }
        Expr::With { bindings, body, .. } => {
            for (_, val) in bindings {
                check_expr(val, file, fn_name, is_fallible)?;
            }
            check_block(body, file, fn_name, is_fallible)?;
        }
        Expr::Call { callee, args, .. } => {
            check_expr(callee, file, fn_name, is_fallible)?;
            for a in args {
                check_expr(&a.value, file, fn_name, is_fallible)?;
            }
        }
        Expr::Binary { left, right, .. } | Expr::Coalesce { left, right, .. } => {
            check_expr(left, file, fn_name, is_fallible)?;
            check_expr(right, file, fn_name, is_fallible)?;
        }
        Expr::Unary { expr: e, .. } | Expr::Cast { expr: e, .. } | Expr::Inout { expr: e, .. } => {
            check_expr(e, file, fn_name, is_fallible)?;
        }
        Expr::Field { obj, .. } => check_expr(obj, file, fn_name, is_fallible)?,
        Expr::Index { obj, idx, .. } => {
            check_expr(obj, file, fn_name, is_fallible)?;
            check_expr(idx, file, fn_name, is_fallible)?;
        }
        Expr::StructLit { fields, .. } => {
            for (_, v) in fields {
                check_expr(v, file, fn_name, is_fallible)?;
            }
        }
        Expr::ListLit { elems, .. } | Expr::TupleLit { elems, .. } => {
            for e in elems {
                check_expr(e, file, fn_name, is_fallible)?;
            }
        }
        Expr::MapLit { entries, .. } => {
            for (k, v) in entries {
                check_expr(k, file, fn_name, is_fallible)?;
                check_expr(v, file, fn_name, is_fallible)?;
            }
        }
        Expr::If { cond, then_blk, else_blk, .. } => {
            check_expr(cond, file, fn_name, is_fallible)?;
            check_block(then_blk, file, fn_name, is_fallible)?;
            if let Some(eb) = else_blk {
                check_block(eb, file, fn_name, is_fallible)?;
            }
        }
        Expr::IfLet { scrutinee, then_blk, else_blk, .. } => {
            check_expr(scrutinee, file, fn_name, is_fallible)?;
            check_block(then_blk, file, fn_name, is_fallible)?;
            if let Some(eb) = else_blk {
                check_block(eb, file, fn_name, is_fallible)?;
            }
        }
        Expr::Arena { body, .. } => {
            check_block(body, file, fn_name, is_fallible)?;
        }
        Expr::Match { scrutinee, arms, .. } => {
            check_expr(scrutinee, file, fn_name, is_fallible)?;
            for a in arms {
                check_expr(&a.body, file, fn_name, is_fallible)?;
            }
        }
        Expr::Block(b) | Expr::Unsafe(b) => check_block(b, file, fn_name, is_fallible)?,
        Expr::Catch { expr: e, body, .. } => {
            check_expr(e, file, fn_name, is_fallible)?;
            check_block(body, file, fn_name, is_fallible)?;
        }
        Expr::InterpStr(parts) => {
            for p in parts {
                if let ExprInterpPart::Expr(e) = p {
                    check_expr(e, file, fn_name, is_fallible)?;
                }
            }
        }
        Expr::Lambda { body, .. } => check_expr(body, file, fn_name, false)?,
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Concurrency {
    Sendable,
    Syncable,
    Freezable,
    PersistentCopy,
}

pub(crate) fn concurrency_safe(
    ty: &crate::codegen::Ty,
    property: Concurrency,
    fields: &impl Fn(&crate::codegen::Ty) -> Vec<crate::codegen::Ty>,
) -> bool {
    use crate::codegen::{Protection, Ty};
    use Concurrency::*;

    fn visit(
        ty: &Ty,
        property: Concurrency,
        fields: &impl Fn(&Ty) -> Vec<Ty>,
        visiting: &mut HashSet<(String, Concurrency)>,
    ) -> bool {
        match ty {
            Ty::Int | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Float | Ty::Bool | Ty::Byte | Ty::Unit | Ty::Err | Ty::Str | Ty::Bytes => true,
            Ty::Option(t) | Ty::Result(t) => visit(t, property, fields, visiting),
            Ty::Tuple(ts) => ts.iter().all(|t| visit(t, property, fields, visiting)),
            Ty::Struct(n) | Ty::Enum(n) | Ty::Newtype(n) => {
                match n.as_str() {
                    "m_std_net__OutBuf" | "m_std_sync__AtomicInt" | "m_std_lmdb__Env" | "m_std_sql__Db" | "m_std_sql__DbOwner" => return matches!(property, Sendable | Syncable),
                    "m_std_net__BytesBuf" | "m_std_bytes__ByteSlab" | "m_std_fs__DirectFile" | "m_std_fs__IoBatch" => return property == Sendable,
                    "m_std_fs__File" | "m_std_fs__BufWriter" | "m_std_lmdb__Txn" | "m_std_lmdb__Cursor" | "m_std_sql__Tx" => return false,
                    _ => {}
                }
                let key = (n.clone(), property);
                if !visiting.insert(key.clone()) { return true; }
                let ok = fields(ty).iter().all(|f| visit(f, property, fields, visiting));
                visiting.remove(&key);
                ok
            }
            Ty::Own(t) => matches!(property, Sendable | Freezable) && visit(t, property, fields, visiting),
            Ty::Vec(t) | Ty::HeapMap(t, _) | Ty::HeapSet(t) => property == Sendable && visit(t, Sendable, fields, visiting),
            Ty::Shared(t) | Ty::Weak(t) => property != Freezable && visit(t, Syncable, fields, visiting),
            Ty::Protected(Protection::Mutex | Protection::RwLock, t) => matches!(property, Sendable | Syncable) && visit(t, Sendable, fields, visiting),
            Ty::Protected(Protection::Frozen, t) => visit(t, Freezable, fields, visiting),
            Ty::Set(_) => property == Freezable,
            Ty::List(t) | Ty::Map(t, _) => property == Freezable && visit(t, Freezable, fields, visiting),
            _ => false,
        }
    }
    visit(ty, property, fields, &mut HashSet::new())
}
