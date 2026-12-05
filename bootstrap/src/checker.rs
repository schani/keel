use crate::ast::*;
use crate::parser::parse_module;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct LoadedProgram {
    pub modules: Vec<LoadedModule>, // topological order, entry module last
    pub entry_idx: usize,
    pub sql_tables: HashMap<String, HashSet<String>>, // table -> columns from ./migrations/*.sql
    pub cap_ids: HashMap<String, i32>,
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
    let sql_tables = load_migrations(&entry_dir);

    // Assign capability IDs and collect global declarations
    let mut cap_ids: HashMap<String, i32> = HashMap::new();
    let mut next_cap_id = 1i32;
    for builtin_cap in &["Db", "Clock", "Log", "Net", "Fs", "Env", "Proc", "Http"] {
        cap_ids.insert((*builtin_cap).to_string(), next_cap_id);
        next_cap_id += 1;
    }

    let mut err_kinds: HashMap<String, i32> = HashMap::new();
    let mut next_err_kind = 100i32;

    for m in &modules {
        for item in &m.file.items {
            match item {
                Item::Capability(c) => {
                    if !cap_ids.contains_key(&c.name) {
                        cap_ids.insert(c.name.clone(), next_cap_id);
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
        sql_tables,
        cap_ids,
        err_kinds,
    };

    // Run static checks: SQL migration verification, capability checks, error-handling discipline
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

fn load_migrations(entry_dir: &Path) -> HashMap<String, HashSet<String>> {
    let mut tables: HashMap<String, HashSet<String>> = HashMap::new();
    let mig_dir = entry_dir.join("migrations");
    if !mig_dir.is_dir() {
        return tables;
    }
    if let Ok(entries) = std::fs::read_dir(&mig_dir) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sql"))
            .collect();
        files.sort();
        for f in files {
            if let Ok(content) = std::fs::read_to_string(&f) {
                parse_create_tables(&content, &mut tables);
            }
        }
    }
    tables
}

fn parse_create_tables(sql: &str, tables: &mut HashMap<String, HashSet<String>>) {
    let upper = sql.to_uppercase();
    let mut pos = 0;
    while let Some(idx) = upper[pos..].find("CREATE TABLE") {
        let start = pos + idx + "CREATE TABLE".len();
        let rest = &sql[start..];
        let rest_up = &upper[start..];
        let mut cur = rest.trim_start();
        let mut cur_up = rest_up.trim_start();
        if cur_up.starts_with("IF NOT EXISTS") {
            cur = cur["IF NOT EXISTS".len()..].trim_start();
            cur_up = cur_up["IF NOT EXISTS".len()..].trim_start();
        }
        let _ = cur_up;
        if let Some(paren) = cur.find('(') {
            let tname = cur[..paren]
                .trim()
                .trim_matches('"')
                .trim_matches('`')
                .to_lowercase();
            let after_paren = &cur[paren + 1..];
            // Find matching closing paren
            let mut depth = 1;
            let mut end = 0;
            for (i, ch) in after_paren.char_indices() {
                if ch == '(' {
                    depth += 1;
                } else if ch == ')' {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
            }
            if end > 0 && !tname.is_empty() {
                let body = &after_paren[..end];
                let cols = tables.entry(tname).or_default();
                for line in body.split(',') {
                    let trimmed = line.trim();
                    let first = trimmed
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches('"')
                        .trim_matches('`');
                    let up = first.to_uppercase();
                    if !first.is_empty()
                        && !matches!(
                            up.as_str(),
                            "PRIMARY" | "FOREIGN" | "UNIQUE" | "CHECK" | "CONSTRAINT"
                        )
                    {
                        cols.insert(first.to_lowercase());
                    }
                }
            }
        }
        pos = start;
    }
}

fn check_program(prog: &LoadedProgram) -> Result<(), String> {
    // Collect known capabilities and check SQL literals + capability discipline
    for m in &prog.modules {
        let mut cap_names: HashSet<String> = prog.cap_ids.keys().cloned().collect();
        for item in &m.file.items {
            if let Item::Capability(c) = item {
                cap_names.insert(c.name.clone());
            }
        }
        for item in &m.file.items {
            match item {
                Item::Fn(f) => {
                    let mut allowed_caps: HashSet<String> = f.uses.iter().cloned().collect();
                    // main() gets root capabilities by default
                    if f.name == "main" {
                        for c in &cap_names {
                            allowed_caps.insert(c.clone());
                        }
                    }
                    check_block(
                        &f.body,
                        &m.file.path,
                        &f.name,
                        !f.err_union.is_empty(),
                        &allowed_caps,
                        &cap_names,
                        &prog.sql_tables,
                    )?;
                }
                Item::Impl(imp) => {
                    for f in &imp.methods {
                        let allowed_caps: HashSet<String> = f.uses.iter().cloned().collect();
                        check_block(
                            &f.body,
                            &m.file.path,
                            &format!("{}.{}", imp.target, f.name),
                            !f.err_union.is_empty(),
                            &allowed_caps,
                            &cap_names,
                            &prog.sql_tables,
                        )?;
                    }
                }
                Item::Test(t) => {
                    // Tests can use `with (...)` to supply capabilities; root test caps allowed
                    check_block(
                        &t.body,
                        &m.file.path,
                        &format!("test \"{}\"", t.name),
                        false,
                        &cap_names,
                        &cap_names,
                        &prog.sql_tables,
                    )?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_block(
    blk: &Block,
    file: &str,
    fn_name: &str,
    is_fallible: bool,
    allowed_caps: &HashSet<String>,
    all_caps: &HashSet<String>,
    sql_tables: &HashMap<String, HashSet<String>>,
) -> Result<(), String> {
    for stmt in &blk.stmts {
        match stmt {
            Stmt::Let { value, .. } => {
                check_expr(value, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::Assign { target, value, .. } => {
                check_expr(target, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_expr(value, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::Expr(e) => {
                check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::Return(Some(e), _) => {
                check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::While { cond, body, .. } => {
                check_expr(cond, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_block(body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::ForRange { start, end, body, .. } => {
                check_expr(start, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_expr(end, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_block(body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::ForIn { iter, body, .. } => {
                check_expr(iter, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_block(body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            Stmt::Defer { body, .. } => {
                check_expr(body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            _ => {}
        }
    }
    if let Some(tail) = &blk.tail {
        check_expr(tail, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
    }
    Ok(())
}

fn check_expr(
    expr: &Expr,
    file: &str,
    fn_name: &str,
    is_fallible: bool,
    allowed_caps: &HashSet<String>,
    all_caps: &HashSet<String>,
    sql_tables: &HashMap<String, HashSet<String>>,
) -> Result<(), String> {
    match expr {
        Expr::Try { expr: inner, line } => {
            if !is_fallible {
                return Err(format!(
                    "{}:{}: cannot use '?' in non-fallible function '{}' (declare a `! Err` return type)",
                    file, line, fn_name
                ));
            }
            check_expr(inner, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::Sql { parts, line } => {
            // Reconstruct template with `?` placeholders and verify against migrations
            let mut tmpl = String::new();
            for p in parts {
                match p {
                    ExprInterpPart::Lit(s) => tmpl.push_str(s),
                    ExprInterpPart::Expr(e) => {
                        tmpl.push('?');
                        check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                    }
                }
            }
            if !sql_tables.is_empty() {
                validate_sql_against_migrations(&tmpl, sql_tables, file, *line)?;
            }
        }
        Expr::With { bindings, body, .. } => {
            let mut inner_caps = allowed_caps.clone();
            for (cap, val) in bindings {
                check_expr(val, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                inner_caps.insert(cap.clone());
            }
            check_block(body, file, fn_name, is_fallible, &inner_caps, all_caps, sql_tables)?;
        }
        Expr::Call { callee, args, line } => {
            // Check capability calls like `Clock.now_ms()` when Clock is a declared capability
            if let Expr::Field { obj, .. } = callee.as_ref() {
                if let Expr::Ident(cap, _) = obj.as_ref() {
                    if all_caps.contains(cap) && !allowed_caps.contains(cap) {
                        // Allow std module functions/types (like Db.open, Clock.system) vs capability calls
                        // Enforce strictly on user-defined capabilities and Clock/Payments/etc.
                        if !matches!(cap.as_str(), "Db" | "Net" | "Fs" | "Env" | "Proc" | "Http" | "Log") {
                            return Err(format!(
                                "{}:{}: function '{}' uses capability '{}' without declaring `uses ({})` or a `with ({} = ...)` block",
                                file, line, fn_name, cap, cap, cap
                            ));
                        }
                    }
                }
            }
            check_expr(callee, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            for a in args {
                check_expr(&a.value, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::Binary { left, right, .. } | Expr::Coalesce { left, right, .. } => {
            check_expr(left, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            check_expr(right, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::Unary { expr: e, .. } | Expr::Cast { expr: e, .. } => {
            check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::Field { obj, .. } => {
            check_expr(obj, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::Index { obj, idx, .. } => {
            check_expr(obj, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            check_expr(idx, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::StructLit { fields, .. } => {
            for (_, v) in fields {
                check_expr(v, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::ListLit { elems, .. } => {
            for e in elems {
                check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::MapLit { entries, .. } => {
            for (k, v) in entries {
                check_expr(k, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                check_expr(v, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::If { cond, then_blk, else_blk, .. } => {
            check_expr(cond, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            check_block(then_blk, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            if let Some(eb) = else_blk {
                check_block(eb, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            check_expr(scrutinee, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            for a in arms {
                check_expr(&a.body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
        }
        Expr::Block(b) | Expr::Scope { body: b, .. } => {
            check_block(b, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::TryTask { max_heap_mb, body, .. } => {
            if let Some(m) = max_heap_mb {
                check_expr(m, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            }
            check_block(body, file, fn_name, false, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::Catch { expr: e, body, .. } => {
            check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
            check_block(body, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
        }
        Expr::InterpStr(parts) => {
            for p in parts {
                if let ExprInterpPart::Expr(e) = p {
                    check_expr(e, file, fn_name, is_fallible, allowed_caps, all_caps, sql_tables)?;
                }
            }
        }
        Expr::Lambda { body, .. } => {
            check_expr(body, file, fn_name, false, allowed_caps, all_caps, sql_tables)?;
        }
        _ => {}
    }
    Ok(())
}

fn validate_sql_against_migrations(
    sql: &str,
    tables: &HashMap<String, HashSet<String>>,
    file: &str,
    line: usize,
) -> Result<(), String> {
    let tokens: Vec<String> = sql
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == ';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    for i in 0..tokens.len() {
        let up = tokens[i].to_uppercase();
        if matches!(up.as_str(), "FROM" | "INTO" | "UPDATE" | "JOIN") {
            if let Some(next) = tokens.get(i + 1) {
                let tname = next.trim_matches('"').trim_matches('`').to_lowercase();
                if !tname.starts_with('(') && !tables.contains_key(&tname) {
                    return Err(format!(
                        "{}:{}: compile-time SQL error: table '{}' does not exist in ./migrations/*.sql",
                        file, line, tname
                    ));
                }
                // Check INSERT INTO table (col1, col2, ...) columns
                if up == "INTO" {
                    if let Some(cols_set) = tables.get(&tname) {
                        if let Some(p_open) = sql.find('(') {
                            if let Some(p_close) = sql[p_open + 1..].find(')') {
                                let col_list = &sql[p_open + 1..p_open + 1 + p_close];
                                if !col_list.contains('?') {
                                    for c in col_list.split(',') {
                                        let cname = c.trim().trim_matches('"').to_lowercase();
                                        if !cname.is_empty() && !cols_set.contains(&cname) {
                                            return Err(format!(
                                                "{}:{}: compile-time SQL error: column '{}' does not exist on table '{}'",
                                                file, line, cname, tname
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
