use crate::ast::*;
use crate::checker::LoadedProgram;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ty {
    Int,
    Float,
    Decimal,
    Bool,
    Byte,
    Str,
    Unit,
    Buf,
    Err,
    SqlQuery,
    Scope,
    JoinHandle(Box<Ty>),
    List(Box<Ty>),
    Map(Box<Ty>),
    Option(Box<Ty>),
    Result(Box<Ty>),
    Secret(Box<Ty>),
    Boxed(Box<Ty>),
    Shared(Box<Ty>),
    SharedVec(Box<Ty>),
    SharedMap(Box<Ty>),
    Struct(String), // C name (e.g. m_main__Order or Order)
    Enum(String),
    Fn(Vec<Ty>, Box<Ty>),
    Unknown,
}

#[derive(Debug, Clone)]
struct StructInfo {
    c_name: String,
    keel_name: String,
    is_schema: bool,
    fields: Vec<(String, Ty, Vec<Attr>, Option<Expr>)>,
}

#[derive(Debug, Clone)]
struct EnumInfo {
    c_name: String,
    keel_name: String,
    variants: Vec<EnumVariantInfo>,
}

#[derive(Debug, Clone)]
struct EnumVariantInfo {
    name: String,
    tag: usize,
    http_status: i32,
    fields: Vec<(String, Ty, Vec<Attr>)>,
}

#[derive(Debug, Clone)]
struct FnSig {
    c_name: String,
    params: Vec<(String, Ty, bool, bool)>,
    ret: Ty,
    is_fallible: bool,
    is_extern: bool,
}

#[derive(Debug, Clone)]
struct LocalVar {
    c_name: String,
    ty: Ty,
    is_mut: bool,
    is_ptr: bool, // e.g. mut self passed by pointer
}

pub struct Codegen<'a> {
    prog: &'a LoadedProgram,
    test_mode: bool,

    // Global resolved tables
    structs: HashMap<String, StructInfo>,       // c_name -> info
    enums: HashMap<String, EnumInfo>,           // c_name -> info
    fns: HashMap<String, FnSig>,                // c_name -> sig
    methods: HashMap<(String, String), FnSig>,  // (type_c_name, method_name) -> sig

    // Per-module name resolution: (mod_idx, name) -> c_name
    type_lookup: HashMap<(usize, String), (String, bool)>, // (c_name, is_enum)
    fn_lookup: HashMap<(usize, String), String>,
    mod_alias_lookup: HashMap<(usize, String), usize>, // (mod_idx, alias/short) -> target_mod_idx
    const_lookup: HashMap<(usize, String), (String, Ty)>,

    // Collected generic wrapper typedefs to emit in header
    needed_opts: BTreeMap<String, Ty>,
    needed_results: BTreeMap<String, Ty>,
    needed_secrets: BTreeMap<String, Ty>,
    needed_helpers: HashSet<String>,

    // Lifted top-level C definitions (closures, defers, task wrappers)
    lifted_decls: String,
    lifted_defs: String,

    // Current function state
    cur_mod: usize,
    cur_fn_ret: Ty,
    cur_fn_fallible: bool,
    cur_defer_mark: String,
    scopes: Vec<HashMap<String, LocalVar>>,
    tmp_counter: usize,
    out: String,
}

pub fn generate_c(prog: &LoadedProgram, test_mode: bool) -> Result<String, String> {
    let mut cg = Codegen {
        prog,
        test_mode,
        structs: HashMap::new(),
        enums: HashMap::new(),
        fns: HashMap::new(),
        methods: HashMap::new(),
        type_lookup: HashMap::new(),
        fn_lookup: HashMap::new(),
        mod_alias_lookup: HashMap::new(),
        const_lookup: HashMap::new(),
        needed_opts: BTreeMap::new(),
        needed_results: BTreeMap::new(),
        needed_secrets: BTreeMap::new(),
        needed_helpers: HashSet::new(),
        lifted_decls: String::new(),
        lifted_defs: String::new(),
        cur_mod: 0,
        cur_fn_ret: Ty::Unit,
        cur_fn_fallible: false,
        cur_defer_mark: String::new(),
        scopes: Vec::new(),
        tmp_counter: 0,
        out: String::new(),
    };
    cg.collect_symbols()?;
    cg.emit_program()
}

impl<'a> Codegen<'a> {
    fn next_tmp(&mut self) -> usize {
        self.tmp_counter += 1;
        self.tmp_counter
    }

    fn c_type(&mut self, ty: &Ty) -> String {
        match ty {
            Ty::Int | Ty::Decimal | Ty::Unit => "int64_t".to_string(),
            Ty::Float => "double".to_string(),
            Ty::Bool => "bool".to_string(),
            Ty::Byte => "uint8_t".to_string(),
            Ty::Str => "KeelStr".to_string(),
            Ty::Buf => "KeelBuf*".to_string(),
            Ty::Err => "KeelErr".to_string(),
            Ty::SqlQuery => "KeelSqlQuery".to_string(),
            Ty::Scope => "KeelScope*".to_string(),
            Ty::JoinHandle(_) => "KeelJoinHandle*".to_string(),
            Ty::List(_) => "KeelList".to_string(),
            Ty::Map(_) => "KeelMap".to_string(),
            Ty::Option(inner) => {
                let m = self.mangle_ty(inner);
                let name = format!("KeelOpt_{}", m);
                self.needed_opts.entry(name.clone()).or_insert_with(|| (**inner).clone());
                name
            }
            Ty::Result(inner) => {
                let m = self.mangle_ty(inner);
                let name = format!("KeelRes_{}", m);
                self.needed_results.entry(name.clone()).or_insert_with(|| (**inner).clone());
                name
            }
            Ty::Secret(inner) => {
                let m = self.mangle_ty(inner);
                let name = format!("KeelSecret_{}", m);
                self.needed_secrets.entry(name.clone()).or_insert_with(|| (**inner).clone());
                name
            }
            Ty::Boxed(inner) => format!("{}*", self.c_type(inner)),
            Ty::Shared(inner) => format!("{}*", self.c_type(inner)),
            Ty::SharedVec(_) | Ty::SharedMap(_) => "int64_t".to_string(),
            Ty::Struct(c) | Ty::Enum(c) => c.clone(),
            Ty::Fn(_, _) => "KeelNetConnFn".to_string(),
            Ty::Unknown => "int64_t".to_string(),
        }
    }

    fn mangle_ty(&self, ty: &Ty) -> String {
        match ty {
            Ty::Int => "Int".to_string(),
            Ty::Float => "Float".to_string(),
            Ty::Decimal => "Dec".to_string(),
            Ty::Bool => "Bool".to_string(),
            Ty::Byte => "Byte".to_string(),
            Ty::Str => "Str".to_string(),
            Ty::Unit => "Unit".to_string(),
            Ty::Buf => "Buf".to_string(),
            Ty::Err => "Err".to_string(),
            Ty::SqlQuery => "SqlQuery".to_string(),
            Ty::Scope => "Scope".to_string(),
            Ty::JoinHandle(inner) => format!("JH_{}", self.mangle_ty(inner)),
            Ty::List(inner) => format!("List_{}", self.mangle_ty(inner)),
            Ty::Map(inner) => format!("Map_{}", self.mangle_ty(inner)),
            Ty::Option(inner) => format!("Opt_{}", self.mangle_ty(inner)),
            Ty::Result(inner) => format!("Res_{}", self.mangle_ty(inner)),
            Ty::Secret(inner) => format!("Sec_{}", self.mangle_ty(inner)),
            Ty::Boxed(inner) => format!("Box_{}", self.mangle_ty(inner)),
            Ty::Shared(inner) => format!("Shared_{}", self.mangle_ty(inner)),
            Ty::SharedVec(inner) => format!("SharedVec_{}", self.mangle_ty(inner)),
            Ty::SharedMap(inner) => format!("SharedMap_{}", self.mangle_ty(inner)),
            Ty::Struct(c) | Ty::Enum(c) => c.clone(),
            Ty::Fn(_, _) => "Closure".to_string(),
            Ty::Unknown => "Any".to_string(),
        }
    }

    fn single_int_field(&self, scn: &str) -> Option<String> {
        let si = self.structs.get(scn)?;
        if si.fields.len() == 1 && si.fields[0].1 == Ty::Int {
            Some(si.fields[0].0.clone())
        } else {
            None
        }
    }

    fn pack_shared_i64(&self, expr_c: &str, ty: &Ty) -> String {
        match ty {
            Ty::Int | Ty::SharedVec(_) | Ty::SharedMap(_) => expr_c.to_string(),
            Ty::Bool | Ty::Byte => format!("((int64_t)({}))", expr_c),
            Ty::Shared(_) | Ty::Boxed(_) => format!("((int64_t)(intptr_t)({}))", expr_c),
            Ty::Struct(scn) => {
                if let Some(fname) = self.single_int_field(scn) {
                    format!("({}).{}", expr_c, sanitize_c_ident(&fname))
                } else {
                    format!("((int64_t)({}))", expr_c)
                }
            }
            _ => format!("((int64_t)({}))", expr_c),
        }
    }

    fn unpack_shared_i64(&mut self, expr_c: &str, ty: &Ty) -> String {
        match ty {
            Ty::Int | Ty::SharedVec(_) | Ty::SharedMap(_) => expr_c.to_string(),
            Ty::Bool => format!("(({}) != 0)", expr_c),
            Ty::Byte => format!("((uint8_t)({}))", expr_c),
            Ty::Shared(inner) | Ty::Boxed(inner) => {
                let ict = self.c_type(inner);
                format!("(({} *)(intptr_t)({}))", ict, expr_c)
            }
            Ty::Struct(scn) => {
                if let Some(fname) = self.single_int_field(scn) {
                    format!("(({}){{ .{} = ({}) }})", scn, sanitize_c_ident(&fname), expr_c)
                } else {
                    expr_c.to_string()
                }
            }
            _ => expr_c.to_string(),
        }
    }

    fn emit_shared_owned_cleanup(&self, fv: &str, inner: &Ty, out: &mut String) {
        if *inner == Ty::Str {
            out.push_str(&format!("    keel_str_free_persist(*{});\n", fv));
        } else if let Ty::Struct(scn) = inner {
            if let Some(si) = self.structs.get(scn) {
                for (fname, fty, _, _) in &si.fields {
                    let sfn = sanitize_c_ident(fname);
                    match fty {
                        Ty::Str => {
                            out.push_str(&format!("    keel_str_free_persist({}->{});\n", fv, sfn));
                        }
                        Ty::SharedVec(_) => {
                            out.push_str(&format!("    keel_intvec_free({}->{});\n", fv, sfn));
                        }
                        Ty::SharedMap(_) => {
                            out.push_str(&format!("    keel_strmap_free({}->{});\n", fv, sfn));
                        }
                        Ty::Struct(fcn) if fcn == "m_std_sync__IntVec" => {
                            out.push_str(&format!("    keel_intvec_free({}->{}.handle);\n", fv, sfn));
                        }
                        Ty::Struct(fcn) if fcn == "m_std_sync__StrMap" => {
                            out.push_str(&format!("    keel_strmap_free({}->{}.handle);\n", fv, sfn));
                        }
                        Ty::Struct(fcn) if fcn == "m_std_sync__AtomicInt" => {
                            out.push_str(&format!("    keel_atomic_free({}->{}.handle);\n", fv, sfn));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn resolve_type(&self, mod_idx: usize, te: &TypeExpr) -> Ty {
        match te {
            TypeExpr::Unit => Ty::Unit,
            TypeExpr::Option(inner) => Ty::Option(Box::new(self.resolve_type(mod_idx, inner))),
            TypeExpr::Result(inner, _) => Ty::Result(Box::new(self.resolve_type(mod_idx, inner))),
            TypeExpr::Fn(params, ret) => Ty::Fn(
                params.iter().map(|p| self.resolve_type(mod_idx, p)).collect(),
                Box::new(self.resolve_type(mod_idx, ret)),
            ),
            TypeExpr::Named(name, args) => match name.as_str() {
                "Int" | "Int64" | "Timestamp" | "Duration" => Ty::Int,
                "Float" | "Float64" => Ty::Float,
                "Decimal" => Ty::Decimal,
                "Bool" => Ty::Bool,
                "Byte" => Ty::Byte,
                "String" | "Uuid" => Ty::Str,
                "Unit" => Ty::Unit,
                "Buf" => Ty::Buf,
                "Err" | "KeelErr" => Ty::Err,
                "SqlQuery" => Ty::SqlQuery,
                "Scope" => Ty::Scope,
                "JoinHandle" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::JoinHandle(Box::new(t))
                }
                "List" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::List(Box::new(t))
                }
                "Map" => {
                    let v = args.last().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Str);
                    Ty::Map(Box::new(v))
                }
                "Secret" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Str);
                    Ty::Secret(Box::new(t))
                }
                "Box" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::Boxed(Box::new(t))
                }
                "Shared" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::Shared(Box::new(t))
                }
                "SharedVec" => {
                    let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::SharedVec(Box::new(t))
                }
                "SharedMap" => {
                    let v = args.last().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                    Ty::SharedMap(Box::new(v))
                }
                _ => {
                    // Qualified name like http.Request or sql.Db
                    if let Some((m_part, t_part)) = name.split_once('.') {
                        if let Some(&target_mod) = self.mod_alias_lookup.get(&(mod_idx, m_part.to_string())) {
                            if let Some((cn, is_enum)) = self.type_lookup.get(&(target_mod, t_part.to_string())) {
                                return if *is_enum { Ty::Enum(cn.clone()) } else { Ty::Struct(cn.clone()) };
                            }
                        }
                    }
                    if let Some((cn, is_enum)) = self.type_lookup.get(&(mod_idx, name.clone())) {
                        return if *is_enum { Ty::Enum(cn.clone()) } else { Ty::Struct(cn.clone()) };
                    }
                    // Fallback search all modules
                    for idx in 0..self.prog.modules.len() {
                        if let Some((cn, is_enum)) = self.type_lookup.get(&(idx, name.clone())) {
                            return if *is_enum { Ty::Enum(cn.clone()) } else { Ty::Struct(cn.clone()) };
                        }
                    }
                    Ty::Int
                }
            },
        }
    }

    fn collect_symbols(&mut self) -> Result<(), String> {
        // Map logical module names to indices
        let mut mod_by_logical: HashMap<String, usize> = HashMap::new();
        for (i, m) in self.prog.modules.iter().enumerate() {
            mod_by_logical.insert(m.logical_name.clone(), i);
        }

        // Pass 1: Register all types, module aliases, functions, constants
        for (i, m) in self.prog.modules.iter().enumerate() {
            for imp in &m.file.imports {
                let logical = imp.path.join(".");
                if let Some(&target_idx) = mod_by_logical.get(&logical) {
                    let alias = imp
                        .alias
                        .clone()
                        .unwrap_or_else(|| imp.path.last().unwrap().clone());
                    self.mod_alias_lookup.insert((i, alias), target_idx);
                }
            }
            for item in &m.file.items {
                match item {
                    Item::Struct(s) => {
                        let cn = format!("{}{}", m.c_prefix, s.name);
                        self.type_lookup.insert((i, s.name.clone()), (cn, false));
                    }
                    Item::Schema(s) => {
                        let cn = format!("{}{}", m.c_prefix, s.name);
                        self.type_lookup.insert((i, s.name.clone()), (cn, false));
                    }
                    Item::Enum(e) => {
                        let cn = format!("{}{}", m.c_prefix, e.name);
                        self.type_lookup.insert((i, e.name.clone()), (cn, true));
                    }
                    Item::Fn(f) => {
                        let cn = if i == self.prog.entry_idx && f.name == "main" {
                            "keel_user_main".to_string()
                        } else {
                            format!("{}{}", m.c_prefix, f.name)
                        };
                        self.fn_lookup.insert((i, f.name.clone()), cn);
                    }
                    Item::ExternFn(ef) => {
                        self.fn_lookup.insert((i, ef.name.clone()), ef.c_name.clone());
                    }
                    _ => {}
                }
            }
        }

        // Pass 1b: Bring explicitly imported or pub symbols from imported modules into module scope
        for (i, m) in self.prog.modules.iter().enumerate() {
            for imp in &m.file.imports {
                let logical = imp.path.join(".");
                if let Some(&target_idx) = mod_by_logical.get(&logical) {
                    if !imp.symbols.is_empty() {
                        for sym in &imp.symbols {
                            if let Some(t) = self.type_lookup.get(&(target_idx, sym.clone())).cloned() {
                                self.type_lookup.insert((i, sym.clone()), t);
                            }
                            if let Some(f) = self.fn_lookup.get(&(target_idx, sym.clone())).cloned() {
                                self.fn_lookup.insert((i, sym.clone()), f);
                            }
                        }
                    } else {
                        for item in &self.prog.modules[target_idx].file.items {
                            match item {
                                Item::Struct(s) if s.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, s.name.clone())).cloned() {
                                        self.type_lookup.entry((i, s.name.clone())).or_insert(t);
                                    }
                                }
                                Item::Schema(s) if s.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, s.name.clone())).cloned() {
                                        self.type_lookup.entry((i, s.name.clone())).or_insert(t);
                                    }
                                }
                                Item::Enum(e) if e.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, e.name.clone())).cloned() {
                                        self.type_lookup.entry((i, e.name.clone())).or_insert(t);
                                    }
                                }
                                Item::Fn(f) if f.is_pub => {
                                    if let Some(fv) = self.fn_lookup.get(&(target_idx, f.name.clone())).cloned() {
                                        self.fn_lookup.entry((i, f.name.clone())).or_insert(fv);
                                    }
                                }
                                Item::ExternFn(ef) if ef.is_pub => {
                                    if let Some(fv) = self.fn_lookup.get(&(target_idx, ef.name.clone())).cloned() {
                                        self.fn_lookup.entry((i, ef.name.clone())).or_insert(fv);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // Pass 2: Resolve struct fields, enum variants, function & method signatures
        for (i, m) in self.prog.modules.iter().enumerate() {
            for item in &m.file.items {
                match item {
                    Item::Struct(s) => {
                        let cn = format!("{}{}", m.c_prefix, s.name);
                        let fields = s
                            .fields
                            .iter()
                            .map(|f| (f.name.clone(), self.resolve_type(i, &f.ty), f.attrs.clone(), f.default.clone()))
                            .collect();
                        self.structs.insert(
                            cn.clone(),
                            StructInfo {
                                c_name: cn,
                                keel_name: s.name.clone(),
                                is_schema: false,
                                fields,
                            },
                        );
                    }
                    Item::Schema(s) => {
                        let cn = format!("{}{}", m.c_prefix, s.name);
                        let fields = s
                            .fields
                            .iter()
                            .map(|f| (f.name.clone(), self.resolve_type(i, &f.ty), f.attrs.clone(), f.default.clone()))
                            .collect();
                        self.structs.insert(
                            cn.clone(),
                            StructInfo {
                                c_name: cn.clone(),
                                keel_name: s.name.clone(),
                                is_schema: true,
                                fields,
                            },
                        );
                        // Register auto-generated schema methods
                        self.methods.insert(
                            (cn.clone(), "validate".to_string()),
                            FnSig {
                                c_name: format!("{}__validate", cn),
                                params: vec![("self".to_string(), Ty::Struct(cn.clone()), false, false)],
                                ret: Ty::Result(Box::new(Ty::Unit)),
                                is_fallible: true,
                                is_extern: false,
                            },
                        );
                        self.methods.insert(
                            (cn.clone(), "to_json".to_string()),
                            FnSig {
                                c_name: format!("{}__to_json", cn),
                                params: vec![("self".to_string(), Ty::Struct(cn.clone()), false, false)],
                                ret: Ty::Str,
                                is_fallible: false,
                                is_extern: false,
                            },
                        );
                        self.methods.insert(
                            (cn.clone(), "from_json".to_string()),
                            FnSig {
                                c_name: format!("{}__from_json", cn),
                                params: vec![("raw".to_string(), Ty::Str, false, false)],
                                ret: Ty::Result(Box::new(Ty::Struct(cn.clone()))),
                                is_fallible: true,
                                is_extern: false,
                            },
                        );
                    }
                    Item::Enum(e) => {
                        let cn = format!("{}{}", m.c_prefix, e.name);
                        let mut variants = Vec::new();
                        for (tag, v) in e.variants.iter().enumerate() {
                            let mut http_status = 400i32;
                            for a in &v.attrs {
                                if a.name == "http" {
                                    if let Some(Expr::Int(code)) = a.args.first() {
                                        http_status = *code as i32;
                                    }
                                }
                            }
                            let fields = v
                                .fields
                                .iter()
                                .map(|f| (f.name.clone(), self.resolve_type(i, &f.ty), f.attrs.clone()))
                                .collect();
                            variants.push(EnumVariantInfo {
                                name: v.name.clone(),
                                tag,
                                http_status,
                                fields,
                            });
                        }
                        self.enums.insert(
                            cn.clone(),
                            EnumInfo {
                                c_name: cn,
                                keel_name: e.name.clone(),
                                variants,
                            },
                        );
                    }
                    Item::Fn(f) => {
                        let cn = self.fn_lookup.get(&(i, f.name.clone())).unwrap().clone();
                        let params = f
                            .params
                            .iter()
                            .map(|p| (p.name.clone(), self.resolve_type(i, &p.ty), p.is_mut, p.is_inout))
                            .collect();
                        let base_ret = self.resolve_type(i, &f.ret_ty);
                        let is_fallible = !f.err_union.is_empty();
                        let ret = if is_fallible {
                            Ty::Result(Box::new(base_ret))
                        } else {
                            base_ret
                        };
                        self.fns.insert(
                            cn.clone(),
                            FnSig {
                                c_name: cn,
                                params,
                                ret,
                                is_fallible,
                                is_extern: false,
                            },
                        );
                    }
                    Item::ExternFn(ef) => {
                        let params = ef
                            .params
                            .iter()
                            .map(|p| (p.name.clone(), self.resolve_type(i, &p.ty), p.is_mut, p.is_inout))
                            .collect();
                        let ret = self.resolve_type(i, &ef.ret_ty);
                        self.fns.insert(
                            ef.c_name.clone(),
                            FnSig {
                                c_name: ef.c_name.clone(),
                                params,
                                ret,
                                is_fallible: false,
                                is_extern: true,
                            },
                        );
                    }
                    Item::Impl(imp) => {
                        let (target_cn, is_enum) = self
                            .type_lookup
                            .get(&(i, imp.target.clone()))
                            .cloned()
                            .unwrap_or_else(|| (format!("{}{}", m.c_prefix, imp.target), false));
                        let self_ty = if is_enum {
                            Ty::Enum(target_cn.clone())
                        } else {
                            Ty::Struct(target_cn.clone())
                        };
                        for meth in &imp.methods {
                            let cn = format!("{}__{}", target_cn, meth.name);
                            let params = meth
                                .params
                                .iter()
                                .map(|p| {
                                    let t = if p.name == "self" {
                                        self_ty.clone()
                                    } else {
                                        self.resolve_type(i, &p.ty)
                                    };
                                    (p.name.clone(), t, p.is_mut, p.is_inout)
                                })
                                .collect();
                            let base_ret = self.resolve_type(i, &meth.ret_ty);
                            let is_fallible = !meth.err_union.is_empty();
                            let ret = if is_fallible {
                                Ty::Result(Box::new(base_ret))
                            } else {
                                base_ret
                            };
                            let sig = FnSig {
                                c_name: cn.clone(),
                                params,
                                ret,
                                is_fallible,
                                is_extern: false,
                            };
                            self.methods.insert((target_cn.clone(), meth.name.clone()), sig.clone());
                            self.fns.insert(cn, sig);
                        }
                    }
                    Item::Const(c) => {
                        let cn = format!("{}CONST_{}", m.c_prefix, c.name);
                        let ty = self.resolve_type(i, &c.ty);
                        self.const_lookup.insert((i, c.name.clone()), (cn, ty));
                    }
                    _ => {}
                }
            }
        }
        // Pass 2b: Propagate pub constants from imported modules
        for (i, m) in self.prog.modules.iter().enumerate() {
            for imp in &m.file.imports {
                let logical = imp.path.join(".");
                if let Some(&target_idx) = mod_by_logical.get(&logical) {
                    for item in &self.prog.modules[target_idx].file.items {
                        if let Item::Const(c) = item {
                            if c.is_pub {
                                if let Some(cv) = self.const_lookup.get(&(target_idx, c.name.clone())).cloned() {
                                    self.const_lookup.entry((i, c.name.clone())).or_insert(cv);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_program(&mut self) -> Result<String, String> {
        // First emit all function bodies, schema helpers, and tests into `body_buf`
        // so that all `needed_opts`, `needed_results`, `needed_secrets`, `lifted_decls`, `lifted_defs` are discovered!
        let mut fn_protos = String::new();
        let mut fn_bodies = String::new();
        let mut const_defs = String::new();
        let mut const_inits = String::new();
        let mut test_fns: Vec<(String, String)> = Vec::new();

        // Emit schema auto-generated functions
        let schema_cnames: Vec<String> = self
            .structs
            .values()
            .filter(|s| s.is_schema)
            .map(|s| s.c_name.clone())
            .collect();
        for scn in schema_cnames {
            let (proto, body) = self.emit_schema_methods(&scn);
            fn_protos.push_str(&proto);
            fn_bodies.push_str(&body);
        }

        // Emit all modules
        for i in 0..self.prog.modules.len() {
            self.cur_mod = i;
            let items = self.prog.modules[i].file.items.clone();
            let prefix = self.prog.modules[i].c_prefix.clone();
            for item in items {
                match item {
                    Item::Const(c) => {
                        let (cn, ty) = self.const_lookup.get(&(i, c.name.clone())).unwrap().clone();
                        let cty = self.c_type(&ty);
                        const_defs.push_str(&format!("static {} {};\n", cty, cn));
                        self.scopes.clear();
                        self.scopes.push(HashMap::new());
                        let (pre, expr_c, _) = self.emit_expr(&c.value, Some(&ty))?;
                        const_inits.push_str(&format!("    {{ {} {} = {}; }}\n", pre, cn, expr_c));
                    }
                    Item::Fn(f) => {
                        let cn = self.fn_lookup.get(&(i, f.name.clone())).unwrap().clone();
                        let sig = self.fns.get(&cn).unwrap().clone();
                        let (proto, body) = self.emit_fn(&sig, &f.body)?;
                        fn_protos.push_str(&proto);
                        fn_bodies.push_str(&body);
                    }
                    Item::Impl(imp) => {
                        let (target_cn, _) = self
                            .type_lookup
                            .get(&(i, imp.target.clone()))
                            .cloned()
                            .unwrap_or_else(|| (format!("{}{}", prefix, imp.target), false));
                        for meth in &imp.methods {
                            let sig = self
                                .methods
                                .get(&(target_cn.clone(), meth.name.clone()))
                                .unwrap()
                                .clone();
                            let (proto, body) = self.emit_fn(&sig, &meth.body)?;
                            fn_protos.push_str(&proto);
                            fn_bodies.push_str(&body);
                        }
                    }
                    Item::Test(t) if self.test_mode => {
                        let tcn = format!("{}__test_{}", prefix, test_fns.len());
                        let sig = FnSig {
                            c_name: tcn.clone(),
                            params: vec![],
                            ret: Ty::Unit,
                            is_fallible: false,
                            is_extern: false,
                        };
                        let (proto, body) = self.emit_fn(&sig, &t.body)?;
                        fn_protos.push_str(&proto);
                        fn_bodies.push_str(&body);
                        test_fns.push((t.name.clone(), tcn));
                    }
                    _ => {}
                }
            }
        }

        // Now assemble the complete C11 translation unit in clean topological order!
        let mut c = String::with_capacity(64 * 1024);
        c.push_str("#include \"keel_rt.h\"\n#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n#include <math.h>\n\n");

        // Built-in core runtime structs
        c.push_str(
            r#"typedef struct {
    int32_t kind;
    int32_t http_status;
    KeelStr code;
    KeelStr public_msg;
    KeelStr internal_msg;
    int64_t payload;
} KeelErr;

typedef struct {
    void *fn;
    void *env;
} KeelClosure;

static inline KeelErr keel_err_simple(KeelStr msg) {
    return (KeelErr){ .kind = 1, .http_status = 500, .code = KEEL_STR("ERR"), .public_msg = msg, .internal_msg = msg, .payload = 0 };
}

static inline KeelErr keel_err_http(int32_t status, KeelStr code, KeelStr pub_msg, KeelStr int_msg) {
    return (KeelErr){ .kind = 2, .http_status = status, .code = code, .public_msg = pub_msg, .internal_msg = int_msg, .payload = 0 };
}

static inline KeelStr keel_decimal_to_str(int64_t scaled) {
    bool neg = scaled < 0;
    int64_t v = neg ? -scaled : scaled;
    int64_t whole = v / 1000000LL;
    int64_t frac = v % 1000000LL;
    char buf[64];
    int n = snprintf(buf, sizeof(buf), "%s%lld.%06lld", neg ? "-" : "", (long long)whole, (long long)frac);
    while (n > 1 && buf[n - 1] == '0' && buf[n - 2] != '.') n--;
    buf[n] = '\0';
    return keel_str_from_cstr(buf);
}

static inline int64_t keel_decimal_mul(int64_t a, int64_t b) {
    return (int64_t)(((__int128)a * (__int128)b) / 1000000LL);
}

static inline int64_t keel_decimal_div(int64_t a, int64_t b) {
    if (b == 0) keel_trap("decimal division by zero");
    return (int64_t)(((__int128)a * 1000000LL) / (__int128)b);
}

static inline KeelStr keel_json_escape(KeelStr s) {
    KeelBuf *b = keel_buf_new(s.len + 8);
    keel_buf_push_byte(b, '"');
    for (int64_t i = 0; i < s.len; i++) {
        uint8_t ch = (uint8_t)s.ptr[i];
        if (ch == '"') keel_buf_push_str(b, KEEL_STR("\\\""));
        else if (ch == '\\') keel_buf_push_str(b, KEEL_STR("\\\\"));
        else if (ch == '\n') keel_buf_push_str(b, KEEL_STR("\\n"));
        else if (ch == '\r') keel_buf_push_str(b, KEEL_STR("\\r"));
        else if (ch == '\t') keel_buf_push_str(b, KEEL_STR("\\t"));
        else keel_buf_push_byte(b, ch);
    }
    keel_buf_push_byte(b, '"');
    return keel_buf_finish(b);
}

/* Fast zero-reflection JSON field extractor used by auto-generated schema decoders */
static bool keel_json_find_field(KeelStr json, KeelStr key, KeelStr *out_val) {
    int64_t i = 0;
    while (i < json.len && (json.ptr[i] == ' ' || json.ptr[i] == '\t' || json.ptr[i] == '\n' || json.ptr[i] == '\r')) i++;
    if (i >= json.len || json.ptr[i] != '{') return false;
    i++;
    int depth = 1;
    while (i < json.len && depth > 0) {
        while (i < json.len && (json.ptr[i] == ' ' || json.ptr[i] == '\t' || json.ptr[i] == '\n' || json.ptr[i] == '\r' || json.ptr[i] == ',')) i++;
        if (i >= json.len || json.ptr[i] == '}') break;
        if (json.ptr[i] != '"') return false;
        i++;
        int64_t ks = i;
        while (i < json.len && json.ptr[i] != '"') { if (json.ptr[i] == '\\') i++; i++; }
        KeelStr cur_key = keel_str_slice(json, ks, i);
        if (i < json.len) i++;
        while (i < json.len && (json.ptr[i] == ' ' || json.ptr[i] == '\t' || json.ptr[i] == '\n' || json.ptr[i] == '\r')) i++;
        if (i >= json.len || json.ptr[i] != ':') return false;
        i++;
        while (i < json.len && (json.ptr[i] == ' ' || json.ptr[i] == '\t' || json.ptr[i] == '\n' || json.ptr[i] == '\r')) i++;
        int64_t vs = i;
        if (i < json.len && json.ptr[i] == '"') {
            i++;
            while (i < json.len && json.ptr[i] != '"') { if (json.ptr[i] == '\\') i++; i++; }
            if (i < json.len) i++;
        } else if (i < json.len && (json.ptr[i] == '{' || json.ptr[i] == '[')) {
            int d = 1; i++;
            bool in_s = false;
            while (i < json.len && d > 0) {
                char ch = json.ptr[i];
                if (ch == '"' && (i == 0 || json.ptr[i - 1] != '\\')) in_s = !in_s;
                else if (!in_s && (ch == '{' || ch == '[')) d++;
                else if (!in_s && (ch == '}' || ch == ']')) d--;
                i++;
            }
        } else {
            while (i < json.len && json.ptr[i] != ',' && json.ptr[i] != '}' && json.ptr[i] != ' ' && json.ptr[i] != '\n' && json.ptr[i] != '\r' && json.ptr[i] != '\t') i++;
        }
        int64_t ve = i;
        if (keel_str_eq(cur_key, key)) {
            *out_val = keel_str_slice(json, vs, ve);
            return true;
        }
    }
    return false;
}

static KeelStr keel_json_unquote(KeelStr s, bool *ok) {
    if (s.len < 2 || s.ptr[0] != '"' || s.ptr[s.len - 1] != '"') {
        if (ok) *ok = false;
        return KEEL_STR("");
    }
    KeelBuf *b = keel_buf_new(s.len);
    for (int64_t i = 1; i < s.len - 1; i++) {
        if (s.ptr[i] == '\\' && i + 1 < s.len - 1) {
            i++;
            switch (s.ptr[i]) {
                case 'n': keel_buf_push_byte(b, '\n'); break;
                case 'r': keel_buf_push_byte(b, '\r'); break;
                case 't': keel_buf_push_byte(b, '\t'); break;
                case '"': keel_buf_push_byte(b, '"'); break;
                case '\\': keel_buf_push_byte(b, '\\'); break;
                default: keel_buf_push_byte(b, (uint8_t)s.ptr[i]); break;
            }
        } else {
            keel_buf_push_byte(b, (uint8_t)s.ptr[i]);
        }
    }
    if (ok) *ok = true;
    return keel_buf_finish(b);
}

static inline KeelStr keel_str_split_join_dummy(void) { return KEEL_STR(""); }

static KeelList keel_str_split(KeelStr s, KeelStr sep) {
    KeelList out = keel_list_new((int32_t)sizeof(KeelStr), 8);
    if (sep.len == 0) {
        keel_list_push(&out, &s);
        return out;
    }
    int64_t pos = 0;
    while (pos <= s.len) {
        int64_t idx = keel_str_index_of(s, sep, pos);
        if (idx < 0) {
            KeelStr part = keel_str_slice(s, pos, s.len);
            keel_list_push(&out, &part);
            break;
        }
        KeelStr part = keel_str_slice(s, pos, idx);
        keel_list_push(&out, &part);
        pos = idx + sep.len;
    }
    return out;
}

static KeelStr keel_list_join(KeelList l, KeelStr sep) {
    KeelBuf *b = keel_buf_new(64);
    int64_t n = keel_list_len(l);
    for (int64_t i = 0; i < n; i++) {
        if (i > 0) keel_buf_push_str(b, sep);
        KeelStr item = *(KeelStr *)keel_list_get_ptr(l, i);
        keel_buf_push_str(b, item);
    }
    return keel_buf_finish(b);
}

"#,
        );

        // 1. Forward struct & enum typedefs
        let mut all_struct_names: Vec<String> = self.structs.keys().cloned().collect();
        all_struct_names.sort();
        for sn in &all_struct_names {
            c.push_str(&format!("typedef struct {} {};\n", sn, sn));
        }
        let mut all_enum_names: Vec<String> = self.enums.keys().cloned().collect();
        all_enum_names.sort();
        for en in &all_enum_names {
            c.push_str(&format!("typedef struct {} {};\n", en, en));
        }
        c.push('\n');

        // 1b. Pre-register any Secret/Option/Result types referenced in struct/enum fields
        let all_struct_fields: Vec<Ty> = self
            .structs
            .values()
            .flat_map(|s| s.fields.iter().map(|(_, t, _, _)| t.clone()))
            .collect();
        let all_enum_fields: Vec<Ty> = self
            .enums
            .values()
            .flat_map(|e| e.variants.iter().flat_map(|v| v.fields.iter().map(|(_, t, _)| t.clone())))
            .collect();
        for ty in all_struct_fields.into_iter().chain(all_enum_fields.into_iter()) {
            let _ = self.c_type(&ty);
        }

        // 2. Emit Secret wrappers for primitive/struct types before structs that use them
        let secrets_clone = self.needed_secrets.clone();
        for (sname, inner) in &secrets_clone {
            if !matches!(inner, Ty::Struct(_) | Ty::Enum(_)) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ {} _val; }} {};\n", it, sname));
            }
        }
        // Emit Opt wrappers for primitives before structs that use Option[Int/String]
        let opts_clone = self.needed_opts.clone();
        for (oname, inner) in &opts_clone {
            if !matches!(inner, Ty::Struct(_) | Ty::Enum(_)) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ bool is_some; {} val; }} {};\n", it, oname));
            }
        }
        c.push('\n');

        // 3. Emit struct & enum definitions in topological dependency order
        let ordered_types = self.topo_sort_types();
        for tname in &ordered_types {
            if let Some(si) = self.structs.get(tname).cloned() {
                c.push_str(&format!("struct {} {{\n", si.c_name));
                if si.fields.is_empty() {
                    c.push_str("    uint8_t _empty;\n");
                } else {
                    for (fname, fty, _, _) in &si.fields {
                        let ct = self.c_type(fty);
                        c.push_str(&format!("    {} {};\n", ct, fname));
                    }
                }
                c.push_str("};\n\n");
            } else if let Some(ei) = self.enums.get(tname).cloned() {
                c.push_str(&format!("struct {} {{\n    int32_t tag;\n", ei.c_name));
                let has_payload = ei.variants.iter().any(|v| !v.fields.is_empty());
                if has_payload {
                    c.push_str("    union {\n");
                    for v in &ei.variants {
                        if !v.fields.is_empty() {
                            c.push_str("        struct {\n");
                            for (fname, fty, _) in &v.fields {
                                let ct = self.c_type(fty);
                                c.push_str(&format!("            {} {};\n", ct, fname));
                            }
                            c.push_str(&format!("        }} v_{};\n", v.name));
                        }
                    }
                    c.push_str("    } data;\n");
                }
                c.push_str("};\n\n");
            }
        }

        // 4. Emit remaining Secret, Option, and Result wrapper typedefs
        for (sname, inner) in &secrets_clone {
            if matches!(inner, Ty::Struct(_) | Ty::Enum(_)) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ {} _val; }} {};\n", it, sname));
            }
        }
        for (oname, inner) in &opts_clone {
            if matches!(inner, Ty::Struct(_) | Ty::Enum(_)) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ bool is_some; {} val; }} {};\n", it, oname));
            }
        }
        let results_clone = self.needed_results.clone();
        for (rname, inner) in &results_clone {
            let it = self.c_type(inner);
            c.push_str(&format!(
                "typedef struct {{ bool is_ok; {} ok; KeelErr err; }} {};\n",
                it, rname
            ));
        }
        c.push('\n');

        // 5. Globals, lifted decls, function prototypes
        c.push_str(&const_defs);
        c.push_str(&self.lifted_decls);
        c.push_str(&fn_protos);
        c.push('\n');

        // 6. Lifted defs & function bodies
        c.push_str(&self.lifted_defs);
        c.push_str(&fn_bodies);

        // 7. Entry point `main`
        c.push_str("\nint main(int argc, char **argv) {\n    keel_rt_init(argc, argv);\n");
        c.push_str(&const_inits);
        if self.test_mode {
            c.push_str("    int passed = 0, failed = 0;\n");
            for (tname, tcn) in &test_fns {
                let esc = escape_c_str(tname);
                c.push_str(&format!(
                    "    {{\n        KeelTaskOutcome _to = keel_task_protect((KeelTaskFn){}, NULL, 64 * 1024 * 1024);\n        if (_to.ok) {{ printf(\"  [PASS] %s\\n\", \"{}\"); passed++; }}\n        else {{ printf(\"  [FAIL] %s: %.*s\\n\", \"{}\", (int)_to.error.len, _to.error.ptr); failed++; }}\n    }}\n",
                    tcn, esc, esc
                ));
            }
            c.push_str("    printf(\"\\nKeel test summary: %d passed, %d failed\\n\", passed, failed);\n    return failed == 0 ? 0 : 1;\n}\n");
        } else {
            if let Some(sig) = self.fns.get("keel_user_main").cloned() {
                if sig.is_fallible {
                    let rc = self.c_type(&sig.ret);
                    c.push_str(&format!(
                        "    {} _r = keel_user_main();\n    if (!_r.is_ok) {{ fprintf(stderr, \"error: %.*s\\n\", (int)_r.err.internal_msg.len, _r.err.internal_msg.ptr); return 1; }}\n",
                        rc
                    ));
                } else {
                    c.push_str("    keel_user_main();\n");
                }
            }
            c.push_str("    return 0;\n}\n");
        }

        Ok(c)
    }

    fn topo_sort_types(&self) -> Vec<String> {
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        let mut all: Vec<String> = self
            .structs
            .keys()
            .chain(self.enums.keys())
            .cloned()
            .collect();
        all.sort();
        for name in all {
            self.topo_visit(&name, &mut visited, &mut order);
        }
        order
    }

    fn topo_visit(&self, name: &str, visited: &mut HashSet<String>, order: &mut Vec<String>) {
        if visited.contains(name) {
            return;
        }
        visited.insert(name.to_string());
        if let Some(si) = self.structs.get(name) {
            for (_, fty, _, _) in &si.fields {
                self.visit_ty_deps(fty, visited, order);
            }
        } else if let Some(ei) = self.enums.get(name) {
            for v in &ei.variants {
                for (_, fty, _) in &v.fields {
                    self.visit_ty_deps(fty, visited, order);
                }
            }
        }
        order.push(name.to_string());
    }

    fn visit_ty_deps(&self, ty: &Ty, visited: &mut HashSet<String>, order: &mut Vec<String>) {
        match ty {
            Ty::Struct(c) | Ty::Enum(c) => self.topo_visit(c, visited, order),
            Ty::Option(i) | Ty::Secret(i) | Ty::Result(i) => self.visit_ty_deps(i, visited, order),
            _ => {}
        }
    }

    fn emit_schema_methods(&mut self, scn: &str) -> (String, String) {
        let si = self.structs.get(scn).unwrap().clone();
        let res_unit = self.c_type(&Ty::Result(Box::new(Ty::Unit)));
        let res_self = self.c_type(&Ty::Result(Box::new(Ty::Struct(scn.to_string()))));

        let mut proto = String::new();
        let mut body = String::new();

        // 1. validate(self) -> Result[Unit]
        let v_sig = format!("static {} {}__validate({} self)", res_unit, scn, scn);
        proto.push_str(&format!("{};\n", v_sig));
        body.push_str(&format!("{} {{\n", v_sig));
        for (fname, fty, attrs, _) in &si.fields {
            let val_expr = match fty {
                Ty::Secret(_) => format!("self.{}._val", fname),
                _ => format!("self.{}", fname),
            };
            let inner_ty = match fty {
                Ty::Secret(i) => (**i).clone(),
                other => other.clone(),
            };
            for attr in attrs {
                match attr.name.as_str() {
                    "non_empty" => {
                        if matches!(inner_ty, Ty::Str) {
                            body.push_str(&format!(
                                "    if ({}.len == 0) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must not be empty\"), KEEL_STR(\"field '{}' empty\")) }};\n",
                                val_expr, res_unit, fname, fname
                            ));
                        } else if matches!(inner_ty, Ty::List(_)) {
                            body.push_str(&format!(
                                "    if (keel_list_len({}) == 0) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must not be empty\"), KEEL_STR(\"field '{}' empty\")) }};\n",
                                val_expr, res_unit, fname, fname
                            ));
                        }
                    }
                    "min_len" => {
                        if let Some(Expr::Int(n)) = attr.args.first() {
                            let len_e = if matches!(inner_ty, Ty::List(_)) {
                                format!("keel_list_len({})", val_expr)
                            } else {
                                format!("{}.len", val_expr)
                            };
                            body.push_str(&format!(
                                "    if ({} < {}) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' length must be >= {}\"), KEEL_STR(\"min_len failed\")) }};\n",
                                len_e, n, res_unit, fname, n
                            ));
                        }
                    }
                    "max_len" => {
                        if let Some(Expr::Int(n)) = attr.args.first() {
                            let len_e = if matches!(inner_ty, Ty::List(_)) {
                                format!("keel_list_len({})", val_expr)
                            } else {
                                format!("{}.len", val_expr)
                            };
                            body.push_str(&format!(
                                "    if ({} > {}) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' length must be <= {}\"), KEEL_STR(\"max_len failed\")) }};\n",
                                len_e, n, res_unit, fname, n
                            ));
                        }
                    }
                    "range" => {
                        if attr.args.len() >= 2 {
                            if let (Expr::Int(lo), Expr::Int(hi)) = (&attr.args[0], &attr.args[1]) {
                                body.push_str(&format!(
                                    "    if ({} < {} || {} > {}) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be between {} and {}\"), KEEL_STR(\"range failed\")) }};\n",
                                    val_expr, lo, val_expr, hi, res_unit, fname, lo, hi
                                ));
                            }
                        }
                    }
                    "min" => {
                        if let Some(Expr::Int(lo)) = attr.args.first() {
                            body.push_str(&format!(
                                "    if ({} < {}) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be >= {}\"), KEEL_STR(\"min failed\")) }};\n",
                                val_expr, lo, res_unit, fname, lo
                            ));
                        }
                    }
                    "format" => {
                        if let Some(Expr::Ident(fmt, _)) = attr.args.first() {
                            if fmt == "email" {
                                body.push_str(&format!(
                                    "    if (keel_str_index_of({}, KEEL_STR(\"@\"), 1) < 0 || keel_str_index_of({}, KEEL_STR(\".\"), 3) < 0) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a valid email\"), KEEL_STR(\"email format failed\")) }};\n",
                                    val_expr, val_expr, res_unit, fname
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        body.push_str(&format!("    return ({}){{ .is_ok = true, .ok = 0 }};\n}}\n\n", res_unit));

        // 2. to_json(self) -> KeelStr
        let j_sig = format!("static KeelStr {}__to_json({} self)", scn, scn);
        proto.push_str(&format!("{};\n", j_sig));
        body.push_str(&format!("{} {{\n    KeelBuf *b = keel_buf_new(128);\n    keel_buf_push_byte(b, '{{');\n", j_sig));
        for (idx, (fname, fty, _, _)) in si.fields.iter().enumerate() {
            if idx > 0 {
                body.push_str("    keel_buf_push_byte(b, ',');\n");
            }
            body.push_str(&format!("    keel_buf_push_str(b, KEEL_STR(\"\\\"{}\\\":\"));\n", fname));
            match fty {
                Ty::Secret(_) => {
                    body.push_str("    keel_buf_push_str(b, KEEL_STR(\"\\\"[REDACTED]\\\"\"));\n");
                }
                Ty::Str => {
                    body.push_str(&format!("    keel_buf_push_str(b, keel_json_escape(self.{}));\n", fname));
                }
                Ty::Int => {
                    body.push_str(&format!("    keel_buf_push_int(b, self.{});\n", fname));
                }
                Ty::Float => {
                    body.push_str(&format!("    keel_buf_push_str(b, keel_str_from_float(self.{}));\n", fname));
                }
                Ty::Decimal => {
                    body.push_str(&format!("    keel_buf_push_str(b, keel_json_escape(keel_decimal_to_str(self.{})));\n", fname));
                }
                Ty::Bool => {
                    body.push_str(&format!("    keel_buf_push_str(b, keel_str_from_bool(self.{}));\n", fname));
                }
                Ty::Struct(inner_scn) if self.structs.get(inner_scn).map(|s| s.is_schema).unwrap_or(false) => {
                    body.push_str(&format!("    keel_buf_push_str(b, {}__to_json(self.{}));\n", inner_scn, fname));
                }
                _ => {
                    body.push_str("    keel_buf_push_str(b, KEEL_STR(\"null\"));\n");
                }
            }
        }
        body.push_str("    keel_buf_push_byte(b, '}');\n    return keel_buf_finish(b);\n}\n\n");

        // 3. from_json(raw: KeelStr) -> Result[Self]
        let f_sig = format!("static {} {}__from_json(KeelStr raw)", res_self, scn);
        proto.push_str(&format!("{};\n", f_sig));
        body.push_str(&format!("{} {{\n    {} obj;\n    memset(&obj, 0, sizeof(obj));\n    KeelStr fv;\n    bool ok;\n", f_sig, scn));
        for (fname, fty, _, default) in &si.fields {
            body.push_str(&format!(
                "    if (keel_json_find_field(raw, KEEL_STR(\"{}\"), &fv)) {{\n",
                fname
            ));
            match fty {
                Ty::Str => {
                    body.push_str(&format!(
                        "        obj.{} = keel_json_unquote(fv, &ok);\n        if (!ok) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a string\"), KEEL_STR(\"bad string\")) }};\n",
                        fname, res_self, fname
                    ));
                }
                Ty::Secret(inner) if matches!(**inner, Ty::Str) => {
                    body.push_str(&format!(
                        "        obj.{}._val = keel_json_unquote(fv, &ok);\n        if (!ok) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a string\"), KEEL_STR(\"bad secret string\")) }};\n",
                        fname, res_self, fname
                    ));
                }
                Ty::Int => {
                    body.push_str(&format!(
                        "        obj.{} = keel_str_to_int(fv, &ok);\n        if (!ok) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be an integer\"), KEEL_STR(\"bad int\")) }};\n",
                        fname, res_self, fname
                    ));
                }
                Ty::Float => {
                    body.push_str(&format!(
                        "        obj.{} = keel_str_to_float(fv, &ok);\n        if (!ok) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a number\"), KEEL_STR(\"bad float\")) }};\n",
                        fname, res_self, fname
                    ));
                }
                Ty::Decimal => {
                    body.push_str(&format!(
                        "        KeelStr ds = (fv.len >= 2 && fv.ptr[0] == '\"') ? keel_json_unquote(fv, &ok) : fv;\n        double dv = keel_str_to_float(ds, &ok);\n        if (!ok) return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a decimal\"), KEEL_STR(\"bad decimal\")) }};\n        obj.{} = (int64_t)llround(dv * 1000000.0);\n",
                        res_self, fname, fname
                    ));
                }
                Ty::Bool => {
                    body.push_str(&format!(
                        "        if (keel_str_eq(fv, KEEL_STR(\"true\"))) obj.{} = true;\n        else if (keel_str_eq(fv, KEEL_STR(\"false\"))) obj.{} = false;\n        else return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"field '{}' must be a bool\"), KEEL_STR(\"bad bool\")) }};\n",
                        fname, fname, res_self, fname
                    ));
                }
                _ => {}
            }
            body.push_str("    } else {\n");
            if let Some(def_e) = default {
                match def_e {
                    Expr::Int(v) => body.push_str(&format!("        obj.{} = {};\n", fname, v)),
                    Expr::Bool(b) => body.push_str(&format!("        obj.{} = {};\n", fname, b)),
                    Expr::Str(s) => body.push_str(&format!("        obj.{} = KEEL_STR(\"{}\");\n", fname, escape_c_str(s))),
                    Expr::Decimal(d) => body.push_str(&format!("        obj.{} = {}LL;\n", fname, d)),
                    _ => {}
                }
            } else {
                body.push_str(&format!(
                    "        return ({}){{ .is_ok = false, .err = keel_err_http(422, KEEL_STR(\"VALIDATION_ERROR\"), KEEL_STR(\"missing required field '{}'\"), KEEL_STR(\"missing field\")) }};\n",
                    res_self, fname
                ));
            }
            body.push_str("    }\n");
        }
        body.push_str(&format!(
            "    {} vr = {}__validate(obj);\n    if (!vr.is_ok) return ({}){{ .is_ok = false, .err = vr.err }};\n    return ({}){{ .is_ok = true, .ok = obj }};\n}}\n\n",
            res_unit, scn, res_self, res_self
        ));

        (proto, body)
    }

    fn emit_fn(&mut self, sig: &FnSig, body: &Block) -> Result<(String, String), String> {
        let ret_c = self.c_type(&sig.ret);
        let mut param_strs = Vec::new();
        self.scopes.clear();
        self.scopes.push(HashMap::new());

        for (pname, pty, is_mut, is_inout) in &sig.params {
            let p_ct = self.c_type(pty);
            let c_pname = sanitize_c_ident(pname);
            if *is_inout || (*is_mut && pname == "self") {
                param_strs.push(format!("{} *{}", p_ct, c_pname));
                self.scopes.last_mut().unwrap().insert(
                    pname.clone(),
                    LocalVar {
                        c_name: c_pname,
                        ty: pty.clone(),
                        is_mut: true,
                        is_ptr: true,
                    },
                );
            } else {
                param_strs.push(format!("{} {}", p_ct, c_pname));
                self.scopes.last_mut().unwrap().insert(
                    pname.clone(),
                    LocalVar {
                        c_name: c_pname,
                        ty: pty.clone(),
                        is_mut: *is_mut,
                        is_ptr: false,
                    },
                );
            }
        }
        let params_c = if param_strs.is_empty() {
            "void".to_string()
        } else {
            param_strs.join(", ")
        };

        let header = format!("static {} {}({})", ret_c, sig.c_name, params_c);
        let proto = format!("{};\n", header);

        self.cur_fn_ret = sig.ret.clone();
        self.cur_fn_fallible = sig.is_fallible;
        let mark_var = format!("__dm_{}", self.next_tmp());
        self.cur_defer_mark = mark_var.clone();

        let (blk_code, tail_expr, tail_ty) = self.emit_block(body, Some(&sig.ret))?;
        let mut fn_c = format!("{} {{\n    KeelDeferNode *{} = keel_defer_mark();\n", header, mark_var);
        fn_c.push_str(&blk_code);
        if let Some(te) = tail_expr {
            if sig.ret == Ty::Unit {
                fn_c.push_str(&format!(
                    "    (void)({});\n    keel_defer_run_until({});\n    return 0;\n",
                    te, mark_var
                ));
            } else {
                let final_val = self.coerce_ret(te, &tail_ty, &sig.ret);
                fn_c.push_str(&format!(
                    "    {} __ret_val = {};\n    keel_defer_run_until({});\n    return __ret_val;\n",
                    ret_c, final_val, mark_var
                ));
            }
        } else {
            fn_c.push_str(&format!("    keel_defer_run_until({});\n", mark_var));
            if sig.ret == Ty::Unit {
                fn_c.push_str("    return 0;\n");
            } else if sig.is_fallible && matches!(&sig.ret, Ty::Result(inner) if **inner == Ty::Unit) {
                fn_c.push_str(&format!("    return ({}){{ .is_ok = true, .ok = 0 }};\n", ret_c));
            }
        }
        fn_c.push_str("}\n\n");
        Ok((proto, fn_c))
    }

    fn coerce_ret(&mut self, expr_c: String, from: &Ty, to: &Ty) -> String {
        if from == to {
            return expr_c;
        }
        if let Ty::Result(inner) = to {
            if !matches!(from, Ty::Result(_)) {
                let rc = self.c_type(to);
                if **inner == Ty::Unit && *from == Ty::Unit {
                    return format!("(({}){{ .is_ok = true, .ok = 0 }})", rc);
                }
                return format!("(({}){{ .is_ok = true, .ok = ({}) }})", rc, expr_c);
            }
        }
        if let Ty::Option(_) = to {
            if !matches!(from, Ty::Option(_)) {
                let oc = self.c_type(to);
                return format!("(({}){{ .is_some = true, .val = ({}) }})", oc, expr_c);
            }
        }
        expr_c
    }

    fn lookup_var(&self, name: &str) -> Option<LocalVar> {
        for sc in self.scopes.iter().rev() {
            if let Some(v) = sc.get(name) {
                return Some(v.clone());
            }
        }
        None
    }

    fn emit_block(
        &mut self,
        blk: &Block,
        expected: Option<&Ty>,
    ) -> Result<(String, Option<String>, Ty), String> {
        self.scopes.push(HashMap::new());
        let mut code = String::new();
        for stmt in &blk.stmts {
            code.push_str(&self.emit_stmt(stmt)?);
        }
        let (tail_c, tail_ty) = if let Some(tail) = &blk.tail {
            let (pre, e, t) = self.emit_expr(tail, expected)?;
            code.push_str(&pre);
            (Some(e), t)
        } else {
            (None, Ty::Unit)
        };
        self.scopes.pop();
        Ok((code, tail_c, tail_ty))
    }

    fn emit_stmt(&mut self, stmt: &Stmt) -> Result<String, String> {
        match stmt {
            Stmt::Let {
                name,
                is_mut,
                ty,
                value,
                ..
            } => {
                let hint = ty.as_ref().map(|t| self.resolve_type(self.cur_mod, t));
                let (pre, val_c, val_ty) = self.emit_expr(value, hint.as_ref())?;
                let final_ty = hint.unwrap_or(val_ty.clone());
                let final_val = self.coerce_ret(val_c, &val_ty, &final_ty);
                let ct = self.c_type(&final_ty);
                let cname = format!("v_{}_{}", sanitize_c_ident(name), self.next_tmp());
                self.scopes.last_mut().unwrap().insert(
                    name.clone(),
                    LocalVar {
                        c_name: cname.clone(),
                        ty: final_ty,
                        is_mut: *is_mut,
                        is_ptr: false,
                    },
                );
                Ok(format!("{}{} {} = {};\n", pre, ct, cname, final_val))
            }
            Stmt::Assign {
                target, op, value, ..
            } => {
                if let Expr::Field { obj, field, .. } = target {
                    let (po, oc, ot) = self.emit_expr(obj, None)?;
                    let mut fty = Ty::Unknown;
                    let mut is_ptr_obj = false;
                    let mut is_shared_obj = false;
                    match &ot {
                        Ty::Shared(inner) | Ty::Boxed(inner) => {
                            is_ptr_obj = true;
                            is_shared_obj = matches!(&ot, Ty::Shared(_));
                            if let Ty::Struct(scn) = inner.as_ref() {
                                fty = self
                                    .structs
                                    .get(scn)
                                    .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                                    .map(|(_, t, _, _)| t.clone())
                                    .unwrap_or(Ty::Unknown);
                            }
                        }
                        Ty::Struct(scn) => {
                            fty = self
                                .structs
                                .get(scn)
                                .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                                .map(|(_, t, _, _)| t.clone())
                                .unwrap_or(Ty::Unknown);
                        }
                        _ => {}
                    }
                    let (pre_v, v_c, v_ty) = self.emit_expr(value, Some(&fty))?;
                    let v_coerced = self.coerce_ret(v_c, &v_ty, &fty);
                    if is_shared_obj && fty == Ty::Str {
                        let shv = format!("__shs_{}", self.next_tmp());
                        let ct = self.c_type(&ot);
                        if *op == AssignOp::Add {
                            return Ok(format!(
                                "{}{}{} {} = {};\nkeel_str_replace_persist(&({}->{}), keel_str_concat({}->{}, {}));\n",
                                po, pre_v, ct, shv, oc, shv, field, shv, field, v_coerced
                            ));
                        }
                        return Ok(format!(
                            "{}{}{} {} = {};\nkeel_str_replace_persist(&({}->{}), {});\n",
                            po, pre_v, ct, shv, oc, shv, field, v_coerced
                        ));
                    }
                    let acc = if is_ptr_obj {
                        format!("({})->{}", oc, field)
                    } else {
                        format!("({}).{}", oc, field)
                    };
                    if fty == Ty::Str && *op == AssignOp::Add {
                        return Ok(format!(
                            "{}{}{} = keel_str_concat({}, {});\n",
                            po, pre_v, acc, acc, v_coerced
                        ));
                    }
                    let op_s = match op {
                        AssignOp::Set => "=",
                        AssignOp::Add => "+=",
                        AssignOp::Sub => "-=",
                        AssignOp::Mul => "*=",
                        AssignOp::Div => "/=",
                    };
                    return Ok(format!("{}{}{} {} {};\n", po, pre_v, acc, op_s, v_coerced));
                }
                let (pre_t, t_c, t_ty) = self.emit_expr(target, None)?;
                let (pre_v, v_c, v_ty) = self.emit_expr(value, Some(&t_ty))?;
                let v_coerced = self.coerce_ret(v_c, &v_ty, &t_ty);
                let op_s = match op {
                    AssignOp::Set => "=",
                    AssignOp::Add => "+=",
                    AssignOp::Sub => "-=",
                    AssignOp::Mul => "*=",
                    AssignOp::Div => "/=",
                };
                if t_ty == Ty::Str && *op == AssignOp::Add {
                    return Ok(format!(
                        "{}{}{} = keel_str_concat({}, {});\n",
                        pre_t, pre_v, t_c, t_c, v_coerced
                    ));
                }
                if let Expr::Index { obj, idx, .. } = target {
                    let (po, oc, ot) = self.emit_expr(obj, None)?;
                    let (pi, ic, _) = self.emit_expr(idx, Some(&Ty::Int))?;
                    if let Ty::List(elem_t) = ot {
                        let ect = self.c_type(&elem_t);
                        let tmp = format!("__lv_{}", self.next_tmp());
                        return Ok(format!(
                            "{}{}{}{} {} = {}; keel_list_set(&{}, {}, &{});\n",
                            po, pi, pre_v, ect, tmp, v_coerced, oc, ic, tmp
                        ));
                    }
                }
                Ok(format!("{}{}{} {} {};\n", pre_t, pre_v, t_c, op_s, v_coerced))
            }
            Stmt::Expr(e) => {
                let (pre, ec, _) = self.emit_expr(e, None)?;
                if ec.is_empty() || ec == "0" {
                    Ok(pre)
                } else {
                    Ok(format!("{}(void)({});\n", pre, ec))
                }
            }
            Stmt::Return(opt_e, _) => {
                let dm = self.cur_defer_mark.clone();
                let fn_ret = self.cur_fn_ret.clone();
                let rc = self.c_type(&fn_ret);
                if let Some(e) = opt_e {
                    let (pre, ec, et) = self.emit_expr(e, Some(&fn_ret))?;
                    let final_v = self.coerce_ret(ec, &et, &fn_ret);
                    let rv = format!("__rv_{}", self.next_tmp());
                    Ok(format!(
                        "{}{} {} = {};\nkeel_defer_run_until({});\nreturn {};\n",
                        pre, rc, rv, final_v, dm, rv
                    ))
                } else if self.cur_fn_fallible && matches!(&fn_ret, Ty::Result(inner) if **inner == Ty::Unit) {
                    Ok(format!(
                        "keel_defer_run_until({});\nreturn ({}){{ .is_ok = true, .ok = 0 }};\n",
                        dm, rc
                    ))
                } else {
                    Ok(format!("keel_defer_run_until({});\nreturn 0;\n", dm))
                }
            }
            Stmt::Break(_) => Ok("break;\n".to_string()),
            Stmt::Continue(_) => Ok("continue;\n".to_string()),
            Stmt::While { cond, body, .. } => {
                let (pc, cc, _) = self.emit_expr(cond, Some(&Ty::Bool))?;
                let (mut bc, btail, _) = self.emit_block(body, None)?;
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                if pc.is_empty() {
                    Ok(format!("while ({}) {{\n{}}}\n", cc, bc))
                } else {
                    Ok(format!("for (;;) {{\n{}if (!({})) break;\n{}}}\n", pc, cc, bc))
                }
            }
            Stmt::ForRange {
                var,
                start,
                end,
                inclusive,
                body,
                ..
            } => {
                let (ps, sc, _) = self.emit_expr(start, Some(&Ty::Int))?;
                let (pe, ec, _) = self.emit_expr(end, Some(&Ty::Int))?;
                let end_v = format!("__end_{}", self.next_tmp());
                let iv = format!("v_{}_{}", sanitize_c_ident(var), self.next_tmp());
                self.scopes.push(HashMap::new());
                self.scopes.last_mut().unwrap().insert(
                    var.clone(),
                    LocalVar {
                        c_name: iv.clone(),
                        ty: Ty::Int,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                let (mut bc, btail, _) = self.emit_block(body, None)?;
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                self.scopes.pop();
                let cmp = if *inclusive { "<=" } else { "<" };
                Ok(format!(
                    "{}{}int64_t {} = {};\nfor (int64_t {} = {}; {} {} {}; {}++) {{\n{}}}\n",
                    ps, pe, end_v, ec, iv, sc, iv, cmp, end_v, iv, bc
                ))
            }
            Stmt::ForIn {
                var, iter, body, ..
            } => {
                let (pi, ic, it) = self.emit_expr(iter, None)?;
                let elem_ty = match &it {
                    Ty::List(e) | Ty::SharedVec(e) => (**e).clone(),
                    Ty::Str => Ty::Byte,
                    _ => Ty::Int,
                };
                let ect = self.c_type(&elem_ty);
                let lv = format!("__lst_{}", self.next_tmp());
                let idxv = format!("__idx_{}", self.next_tmp());
                let iv = format!("v_{}_{}", sanitize_c_ident(var), self.next_tmp());
                self.scopes.push(HashMap::new());
                self.scopes.last_mut().unwrap().insert(
                    var.clone(),
                    LocalVar {
                        c_name: iv.clone(),
                        ty: elem_ty.clone(),
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                let (mut bc, btail, _) = self.emit_block(body, None)?;
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                self.scopes.pop();
                if matches!(it, Ty::Str) {
                    Ok(format!(
                        "{}KeelStr {} = {};\nfor (int64_t {} = 0; {} < {}.len; {}++) {{\nuint8_t {} = (uint8_t){}.ptr[{}];\n{}}}\n",
                        pi, lv, ic, idxv, idxv, lv, idxv, iv, lv, idxv, bc
                    ))
                } else if matches!(it, Ty::SharedVec(_)) {
                    let lenv = format!("__len_{}", self.next_tmp());
                    let raw = format!("keel_intvec_get({}, {})", lv, idxv);
                    let unpacked = self.unpack_shared_i64(&raw, &elem_ty);
                    Ok(format!(
                        "{}int64_t {} = {};\nint64_t {} = keel_intvec_len({});\nfor (int64_t {} = 0; {} < {}; {}++) {{\n{} {} = {};\n{}}}\n",
                        pi, lv, ic, lenv, lv, idxv, idxv, lenv, idxv, ect, iv, unpacked, bc
                    ))
                } else {
                    Ok(format!(
                        "{}KeelList {} = {};\nfor (int64_t {} = 0; {} < keel_list_len({}); {}++) {{\n{} {} = *({} *)keel_list_get_ptr({}, {});\n{}}}\n",
                        pi, lv, ic, idxv, idxv, lv, idxv, ect, iv, ect, lv, idxv, bc
                    ))
                }
            }
            Stmt::Defer { body, .. } => {
                // Capture all visible local variables into an arena-allocated env struct
                let id = self.next_tmp();
                let env_ty = format!("__KeelDeferEnv_{}", id);
                let fn_name = format!("__keel_defer_fn_{}", id);
                let vars = self.collect_visible_vars();

                let mut env_decl = format!("typedef struct {{\n");
                if vars.is_empty() {
                    env_decl.push_str("    uint8_t _empty;\n");
                } else {
                    for (_, lv) in &vars {
                        let ct = self.c_type(&lv.ty);
                        if lv.is_ptr {
                            env_decl.push_str(&format!("    {} *{};\n", ct, lv.c_name));
                        } else {
                            env_decl.push_str(&format!("    {} {};\n", ct, lv.c_name));
                        }
                    }
                }
                env_decl.push_str(&format!("}} {};\nstatic void {}(void *__raw_env);\n", env_ty, fn_name));
                self.lifted_decls.push_str(&env_decl);

                // Emit defer body in lifted function
                let saved_scopes = self.scopes.clone();
                let saved_ret = self.cur_fn_ret.clone();
                let saved_fallible = self.cur_fn_fallible;
                self.scopes = vec![HashMap::new()];
                let mut unpack = String::new();
                for (k, lv) in &vars {
                    let ct = self.c_type(&lv.ty);
                    if lv.is_ptr {
                        unpack.push_str(&format!("    {} *{} = __env->{};\n", ct, lv.c_name, lv.c_name));
                    } else {
                        unpack.push_str(&format!("    {} {} = __env->{};\n", ct, lv.c_name, lv.c_name));
                    }
                    self.scopes[0].insert(k.clone(), lv.clone());
                }
                self.cur_fn_ret = Ty::Unit;
                self.cur_fn_fallible = false;
                let (pre_b, eb, _) = self.emit_expr(body, None)?;
                self.scopes = saved_scopes;
                self.cur_fn_ret = saved_ret;
                self.cur_fn_fallible = saved_fallible;

                self.lifted_defs.push_str(&format!(
                    "static void {}(void *__raw_env) {{\n    {} *__env = ({} *)__raw_env;\n    (void)__env;\n{}{}(void)({});\n}}\n",
                    fn_name, env_ty, env_ty, unpack, pre_b, eb
                ));

                // Allocate env on heap + push heap-owned defer node (survives arena_reset_current)
                let mut push_code = format!(
                    "{} *__denv_{} = ({} *)keel_alloc_global(sizeof({}));\n",
                    env_ty, id, env_ty, env_ty
                );
                for (_, lv) in &vars {
                    push_code.push_str(&format!("__denv_{}->{} = {};\n", id, lv.c_name, lv.c_name));
                }
                push_code.push_str(&format!(
                    "keel_defer_push_heap({}, __denv_{});\n",
                    fn_name, id
                ));
                Ok(push_code)
            }
        }
    }

    fn collect_visible_vars(&self) -> Vec<(String, LocalVar)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for sc in self.scopes.iter().rev() {
            let mut keys: Vec<&String> = sc.keys().collect();
            keys.sort();
            for k in keys {
                if seen.insert(k.clone()) {
                    out.push((k.clone(), sc[k].clone()));
                }
            }
        }
        out
    }

    fn emit_expr(&mut self, expr: &Expr, expected: Option<&Ty>) -> Result<(String, String, Ty), String> {
        match expr {
            Expr::Int(v) => Ok((String::new(), format!("{}LL", v), Ty::Int)),
            Expr::Float(v) => {
                let s = if v.fract() == 0.0 {
                    format!("{:.1}", v)
                } else {
                    format!("{}", v)
                };
                Ok((String::new(), s, Ty::Float))
            }
            Expr::Decimal(scaled) => Ok((String::new(), format!("{}LL", scaled), Ty::Decimal)),
            Expr::Bool(b) => Ok((String::new(), if *b { "true" } else { "false" }.to_string(), Ty::Bool)),
            Expr::Str(s) => Ok((
                String::new(),
                format!("KEEL_STR(\"{}\")", escape_c_str(s)),
                Ty::Str,
            )),
            Expr::Unit => Ok((String::new(), "0".to_string(), Ty::Unit)),

            Expr::InterpStr(parts) => {
                let bv = format!("__ib_{}", self.next_tmp());
                let mut pre = format!("KeelBuf *{} = keel_buf_new(64);\n", bv);
                for p in parts {
                    match p {
                        ExprInterpPart::Lit(s) => {
                            pre.push_str(&format!(
                                "keel_buf_push_str({}, KEEL_STR(\"{}\"));\n",
                                bv,
                                escape_c_str(s)
                            ));
                        }
                        ExprInterpPart::Expr(e) => {
                            let (pe, ec, et) = self.emit_expr(e, None)?;
                            pre.push_str(&pe);
                            let as_str = self.val_to_str_expr(&ec, &et);
                            pre.push_str(&format!("keel_buf_push_str({}, {});\n", bv, as_str));
                        }
                    }
                }
                Ok((pre, format!("keel_buf_finish({})", bv), Ty::Str))
            }

            Expr::Sql { parts, .. } => {
                let qv = format!("__sql_{}", self.next_tmp());
                let pv = format!("__sqlp_{}", self.next_tmp());
                let mut tmpl = String::new();
                let mut pre = format!(
                    "KeelList {} = keel_list_new((int32_t)sizeof(KeelSqlParam), 8);\n",
                    pv
                );
                for p in parts {
                    match p {
                        ExprInterpPart::Lit(s) => tmpl.push_str(s),
                        ExprInterpPart::Expr(e) => {
                            tmpl.push('?');
                            let (pe, ec, et) = self.emit_expr(e, None)?;
                            pre.push_str(&pe);
                            let ptmp = format!("__sp_{}", self.next_tmp());
                            match et {
                                Ty::Int | Ty::Decimal => {
                                    pre.push_str(&format!(
                                        "KeelSqlParam {} = {{ .tag = 0, .i_val = ({}) }};\nkeel_list_push(&{}, &{});\n",
                                        ptmp, ec, pv, ptmp
                                    ));
                                }
                                Ty::Float => {
                                    pre.push_str(&format!(
                                        "KeelSqlParam {} = {{ .tag = 1, .f_val = ({}) }};\nkeel_list_push(&{}, &{});\n",
                                        ptmp, ec, pv, ptmp
                                    ));
                                }
                                Ty::Bool => {
                                    pre.push_str(&format!(
                                        "KeelSqlParam {} = {{ .tag = 0, .i_val = ({}) ? 1 : 0 }};\nkeel_list_push(&{}, &{});\n",
                                        ptmp, ec, pv, ptmp
                                    ));
                                }
                                Ty::Str => {
                                    pre.push_str(&format!(
                                        "KeelSqlParam {} = {{ .tag = 2, .s_val = ({}) }};\nkeel_list_push(&{}, &{});\n",
                                        ptmp, ec, pv, ptmp
                                    ));
                                }
                                _ => {
                                    let s = self.val_to_str_expr(&ec, &et);
                                    pre.push_str(&format!(
                                        "KeelSqlParam {} = {{ .tag = 2, .s_val = ({}) }};\nkeel_list_push(&{}, &{});\n",
                                        ptmp, s, pv, ptmp
                                    ));
                                }
                            }
                        }
                    }
                }
                pre.push_str(&format!(
                    "KeelSqlQuery {} = {{ .sql = KEEL_STR(\"{}\"), .params = {} }};\n",
                    qv,
                    escape_c_str(&tmpl),
                    pv
                ));
                Ok((pre, qv, Ty::SqlQuery))
            }

            Expr::Ident(name, _) => {
                if name == "None" {
                    let opt_ty = match expected {
                        Some(Ty::Option(inner)) => Ty::Option(inner.clone()),
                        Some(Ty::Result(inner)) => match inner.as_ref() {
                            Ty::Option(oi) => Ty::Option(oi.clone()),
                            _ => Ty::Option(Box::new(Ty::Int)),
                        },
                        _ => Ty::Option(Box::new(Ty::Int)),
                    };
                    let oc = self.c_type(&opt_ty);
                    return Ok((String::new(), format!("(({}){{ .is_some = false }})", oc), opt_ty));
                }
                if let Some(lv) = self.lookup_var(name) {
                    let expr_s = if lv.is_ptr {
                        format!("(*{})", lv.c_name)
                    } else {
                        lv.c_name
                    };
                    return Ok((String::new(), expr_s, lv.ty));
                }
                if let Some((cn, ty)) = self.const_lookup.get(&(self.cur_mod, name.clone())).cloned() {
                    return Ok((String::new(), cn, ty));
                }
                // Check if bare enum variant matching expected enum
                if let Some(Ty::Enum(en)) = expected {
                    if let Some(ei) = self.enums.get(en).cloned() {
                        if let Some(v) = ei.variants.iter().find(|v| v.name == *name) {
                            return Ok((
                                String::new(),
                                format!("(({}){{ .tag = {} }})", en, v.tag),
                                Ty::Enum(en.clone()),
                            ));
                        }
                    }
                }
                if let Some(fn_cn) = self.fn_lookup.get(&(self.cur_mod, name.clone())).cloned() {
                    let ret = self.fns.get(&fn_cn).map(|s| s.ret.clone()).unwrap_or(Ty::Unit);
                    return Ok((String::new(), fn_cn, Ty::Fn(vec![], Box::new(ret))));
                }
                Ok((String::new(), sanitize_c_ident(name), Ty::Unknown))
            }

            Expr::Unary { op, expr: inner, .. } => {
                let (pre, ec, et) = self.emit_expr(inner, expected)?;
                match op {
                    UnaryOp::Neg => Ok((pre, format!("(-({}))", ec), et)),
                    UnaryOp::Not => Ok((pre, format!("(!({}))", ec), Ty::Bool)),
                }
            }

            Expr::Binary { op, left, right, .. } => {
                let (pl, lc, lt) = self.emit_expr(left, None)?;
                let (pr, rc, rt) = self.emit_expr(right, Some(&lt))?;
                let pre = format!("{}{}", pl, pr);
                if lt == Ty::Str && rt == Ty::Str {
                    match op {
                        BinOp::Add => return Ok((pre, format!("keel_str_concat({}, {})", lc, rc), Ty::Str)),
                        BinOp::Eq => return Ok((pre, format!("keel_str_eq({}, {})", lc, rc), Ty::Bool)),
                        BinOp::Ne => return Ok((pre, format!("(!keel_str_eq({}, {}))", lc, rc), Ty::Bool)),
                        BinOp::Lt => return Ok((pre, format!("(keel_str_cmp({}, {}) < 0)", lc, rc), Ty::Bool)),
                        BinOp::Le => return Ok((pre, format!("(keel_str_cmp({}, {}) <= 0)", lc, rc), Ty::Bool)),
                        BinOp::Gt => return Ok((pre, format!("(keel_str_cmp({}, {}) > 0)", lc, rc), Ty::Bool)),
                        BinOp::Ge => return Ok((pre, format!("(keel_str_cmp({}, {}) >= 0)", lc, rc), Ty::Bool)),
                        _ => {}
                    }
                }
                if lt == Ty::Decimal || rt == Ty::Decimal {
                    match op {
                        BinOp::Mul => return Ok((pre, format!("keel_decimal_mul({}, {})", lc, rc), Ty::Decimal)),
                        BinOp::Div => return Ok((pre, format!("keel_decimal_div({}, {})", lc, rc), Ty::Decimal)),
                        BinOp::Add => return Ok((pre, format!("(({}) + ({}))", lc, rc), Ty::Decimal)),
                        BinOp::Sub => return Ok((pre, format!("(({}) - ({}))", lc, rc), Ty::Decimal)),
                        _ => {}
                    }
                }
                if *op == BinOp::Div && lt == Ty::Int {
                    return Ok((pre, format!("keel_div_i64({}, {})", lc, rc), Ty::Int));
                }
                if *op == BinOp::Mod && lt == Ty::Int {
                    return Ok((pre, format!("keel_mod_i64({}, {})", lc, rc), Ty::Int));
                }
                let op_s = match op {
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                    BinOp::Mod => "%",
                    BinOp::Eq => "==",
                    BinOp::Ne => "!=",
                    BinOp::Lt => "<",
                    BinOp::Le => "<=",
                    BinOp::Gt => ">",
                    BinOp::Ge => ">=",
                    BinOp::And => "&&",
                    BinOp::Or => "||",
                    BinOp::BitAnd => "&",
                    BinOp::BitOr => "|",
                    BinOp::BitXor => "^",
                    BinOp::Shl => "<<",
                    BinOp::Shr => ">>",
                };
                let res_ty = match op {
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::And | BinOp::Or => Ty::Bool,
                    _ => {
                        if lt == Ty::Float || rt == Ty::Float {
                            Ty::Float
                        } else if (lt == Ty::Byte && rt == Ty::Int) || (lt == Ty::Int && rt == Ty::Byte) {
                            Ty::Int
                        } else {
                            lt
                        }
                    }
                };
                Ok((pre, format!("(({}) {} ({}))", lc, op_s, rc), res_ty))
            }

            Expr::Inout { expr: inner, .. } => {
                if let Expr::Ident(name, _) = inner.as_ref() {
                    if let Some(lv) = self.lookup_var(name) {
                        if lv.is_ptr {
                            return Ok((String::new(), lv.c_name, lv.ty));
                        }
                    }
                }
                let (pre, ic, it) = self.emit_expr(inner, expected)?;
                Ok((pre, format!("(&({}))", ic), it))
            }

            Expr::Cast { expr: inner, ty, .. } => {
                let target_ty = self.resolve_type(self.cur_mod, ty);
                let (pre, ec, et) = self.emit_expr(inner, None)?;
                if target_ty == Ty::Str {
                    return Ok((pre, self.val_to_str_expr(&ec, &et), Ty::Str));
                }
                let ct = self.c_type(&target_ty);
                Ok((pre, format!("(({})({}))", ct, ec), target_ty))
            }

            Expr::Field { obj, field, .. } => {
                // Module constant: mod.CONST
                if let Expr::Ident(m_alias, _) = obj.as_ref() {
                    if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_alias.clone())) {
                        if let Some((cn, ty)) = self.const_lookup.get(&(target_mod, field.clone())).cloned() {
                            return Ok((String::new(), cn, ty));
                        }
                    }
                    // Enum unit variant: MyEnum.Variant
                    if let Some((ecn, true)) = self.type_lookup.get(&(self.cur_mod, m_alias.clone())).cloned() {
                        if let Some(ei) = self.enums.get(&ecn).cloned() {
                            if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                return Ok((
                                    String::new(),
                                    format!("(({}){{ .tag = {} }})", ecn, v.tag),
                                    Ty::Enum(ecn),
                                ));
                            }
                        }
                    }
                }
                // Qualified enum variant: mod.MyEnum.Variant
                if let Expr::Field { obj: m_obj, field: e_name, .. } = obj.as_ref() {
                    if let Expr::Ident(m_alias, _) = m_obj.as_ref() {
                        if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_alias.clone())) {
                            if let Some((ecn, true)) = self.type_lookup.get(&(target_mod, e_name.clone())).cloned() {
                                if let Some(ei) = self.enums.get(&ecn).cloned() {
                                    if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                        return Ok((
                                            String::new(),
                                            format!("(({}){{ .tag = {} }})", ecn, v.tag),
                                            Ty::Enum(ecn),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }

                let (po, oc, ot) = self.emit_expr(obj, None)?;
                match &ot {
                    Ty::Struct(scn) => {
                        let fty = self
                            .structs
                            .get(scn)
                            .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                            .map(|(_, t, _, _)| t.clone())
                            .unwrap_or(Ty::Unknown);
                        Ok((po, format!("({}).{}", oc, field), fty))
                    }
                    Ty::Boxed(inner) | Ty::Shared(inner) => {
                        if let Ty::Struct(scn) = inner.as_ref() {
                            let fty = self
                                .structs
                                .get(scn)
                                .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                                .map(|(_, t, _, _)| t.clone())
                                .unwrap_or(Ty::Unknown);
                            return Ok((po, format!("({})->{}", oc, field), fty));
                        }
                        Ok((po, format!("({})->{}", oc, field), Ty::Unknown))
                    }
                    Ty::Err => {
                        let fty = match field.as_str() {
                            "http_status" | "kind" | "payload" => Ty::Int,
                            _ => Ty::Str,
                        };
                        Ok((po, format!("({}).{}", oc, field), fty))
                    }
                    Ty::Str if field == "len" => Ok((po, format!("({}).len", oc), Ty::Int)),
                    Ty::SqlQuery if field == "sql" => Ok((po, format!("({}).sql", oc), Ty::Str)),
                    _ => Ok((po, format!("({}).{}", oc, field), Ty::Unknown)),
                }
            }

            Expr::Index { obj, idx, .. } => {
                let (po, oc, ot) = self.emit_expr(obj, None)?;
                let (pi, ic, _) = self.emit_expr(idx, Some(&Ty::Int))?;
                let pre = format!("{}{}", po, pi);
                match ot {
                    Ty::List(elem_t) => {
                        let ect = self.c_type(&elem_t);
                        Ok((
                            pre,
                            format!("(*({} *)keel_list_get_ptr({}, {}))", ect, oc, ic),
                            *elem_t,
                        ))
                    }
                    Ty::SharedVec(elem_t) => {
                        let raw = format!("keel_intvec_get({}, {})", oc, ic);
                        let unpacked = self.unpack_shared_i64(&raw, &elem_t);
                        Ok((pre, unpacked, *elem_t))
                    }
                    Ty::Str => Ok((pre, format!("keel_str_byte_at({}, {})", oc, ic), Ty::Byte)),
                    _ => Ok((pre, format!("({})[{}]", oc, ic), Ty::Unknown)),
                }
            }

            Expr::StructLit { name, fields, .. } => {
                let scn = self.resolve_struct_cname(name)?;
                let si = self.structs.get(&scn).cloned().ok_or_else(|| format!("unknown struct '{}'", name))?;
                let sv = format!("__st_{}", self.next_tmp());
                let mut pre = format!("{} {};\nmemset(&{}, 0, sizeof({}));\n", scn, sv, sv, sv);
                let mut provided = HashSet::new();
                for (fname, fexpr) in fields {
                    provided.insert(fname.clone());
                    let fty = si
                        .fields
                        .iter()
                        .find(|(n, _, _, _)| n == fname)
                        .map(|(_, t, _, _)| t.clone());
                    let (pf, fc, ft) = self.emit_expr(fexpr, fty.as_ref())?;
                    pre.push_str(&pf);
                    let coerced = if let Some(ref target) = fty {
                        self.coerce_ret(fc, &ft, target)
                    } else {
                        fc
                    };
                    pre.push_str(&format!("{}.{} = {};\n", sv, fname, coerced));
                }
                // Apply default values for omitted schema/struct fields
                for (fname, fty, _, def) in &si.fields {
                    if !provided.contains(fname) {
                        if let Some(de) = def {
                            let (pd, dc, dt) = self.emit_expr(de, Some(fty))?;
                            pre.push_str(&pd);
                            let coerced = self.coerce_ret(dc, &dt, fty);
                            pre.push_str(&format!("{}.{} = {};\n", sv, fname, coerced));
                        }
                    }
                }
                Ok((pre, sv, Ty::Struct(scn)))
            }

            Expr::ListLit { elems, .. } => {
                let elem_hint = match expected {
                    Some(Ty::List(e)) => Some((**e).clone()),
                    _ => None,
                };
                let mut emitted = Vec::new();
                let mut inferred_elem = elem_hint.clone();
                let mut pre = String::new();
                for e in elems {
                    let (pe, ec, et) = self.emit_expr(e, inferred_elem.as_ref())?;
                    pre.push_str(&pe);
                    if inferred_elem.is_none() && et != Ty::Unknown {
                        inferred_elem = Some(et.clone());
                    }
                    emitted.push((ec, et));
                }
                let ety = inferred_elem.unwrap_or(Ty::Int);
                let ect = self.c_type(&ety);
                let lv = format!("__ll_{}", self.next_tmp());
                pre.push_str(&format!(
                    "KeelList {} = keel_list_new((int32_t)sizeof({}), {});\n",
                    lv,
                    ect,
                    emitted.len().max(4)
                ));
                for (ec, et) in emitted {
                    let coerced = self.coerce_ret(ec, &et, &ety);
                    let ev = format!("__le_{}", self.next_tmp());
                    pre.push_str(&format!(
                        "{} {} = {};\nkeel_list_push(&{}, &{});\n",
                        ect, ev, coerced, lv, ev
                    ));
                }
                Ok((pre, lv, Ty::List(Box::new(ety))))
            }

            Expr::Call { callee, args, line } => self.emit_call(callee, args, expected, *line),

            Expr::Block(blk) => {
                let (code, tail, ty) = self.emit_block(blk, expected)?;
                if let Some(te) = tail {
                    let tv = format!("__blk_{}", self.next_tmp());
                    let ct = self.c_type(&ty);
                    Ok((
                        format!("{} {};\n{{\n{}{} = {};\n}}\n", ct, tv, code, tv, te),
                        tv,
                        ty,
                    ))
                } else {
                    Ok((format!("{{\n{}}}\n", code), "0".to_string(), Ty::Unit))
                }
            }

            Expr::If {
                cond,
                then_blk,
                else_blk,
                ..
            } => {
                let (pc, cc, _) = self.emit_expr(cond, Some(&Ty::Bool))?;
                let (tc, ttail, tty) = self.emit_block(then_blk, expected)?;
                if let Some(eb) = else_blk {
                    let exp_else = expected.or(if ttail.is_some() { Some(&tty) } else { None });
                    let (ec, etail, ety) = self.emit_block(eb, exp_else)?;
                    match (ttail, etail) {
                        (Some(tt), Some(et)) => {
                            let res_ty = if tty != Ty::Unknown && tty != Ty::Unit {
                                tty.clone()
                            } else {
                                ety.clone()
                            };
                            let ct = self.c_type(&res_ty);
                            let iv = format!("__if_{}", self.next_tmp());
                            let tt_c = self.coerce_ret(tt, &tty, &res_ty);
                            let et_c = self.coerce_ret(et, &ety, &res_ty);
                            return Ok((
                                format!(
                                    "{}{} {};\nif ({}) {{\n{}{} = {};\n}} else {{\n{}{} = {};\n}}\n",
                                    pc, ct, iv, cc, tc, iv, tt_c, ec, iv, et_c
                                ),
                                iv,
                                res_ty,
                            ));
                        }
                        (tt_opt, et_opt) => {
                            let mut tc2 = tc;
                            if let Some(t) = tt_opt {
                                if !t.is_empty() && t != "0" { tc2.push_str(&format!("(void)({});\n", t)); }
                            }
                            let mut ec2 = ec;
                            if let Some(t) = et_opt {
                                if !t.is_empty() && t != "0" { ec2.push_str(&format!("(void)({});\n", t)); }
                            }
                            return Ok((
                                format!("{}if ({}) {{\n{}}} else {{\n{}}}\n", pc, cc, tc2, ec2),
                                "0".to_string(),
                                Ty::Unit,
                            ));
                        }
                    }
                } else {
                    let mut tc2 = tc;
                    if let Some(t) = ttail {
                        if !t.is_empty() && t != "0" { tc2.push_str(&format!("(void)({});\n", t)); }
                    }
                    Ok((
                        format!("{}if ({}) {{\n{}}}\n", pc, cc, tc2),
                        "0".to_string(),
                        Ty::Unit,
                    ))
                }
            }

            Expr::Match { scrutinee, arms, .. } => self.emit_match(scrutinee, arms, expected),

            Expr::Try { expr: inner, .. } => {
                let (pi, ic, it) = self.emit_expr(inner, None)?;
                let ok_ty = match it {
                    Ty::Result(ok) => *ok,
                    other => other,
                };
                let rct = self.c_type(&Ty::Result(Box::new(ok_ty.clone())));
                let fn_ret_c = self.c_type(&self.cur_fn_ret.clone());
                let rv = format!("__try_{}", self.next_tmp());
                let dm = self.cur_defer_mark.clone();
                let pre = format!(
                    "{}{} {} = {};\nif (!{}.is_ok) {{\n    keel_defer_run_until({});\n    return ({}){{ .is_ok = false, .err = {}.err }};\n}}\n",
                    pi, rct, rv, ic, rv, dm, fn_ret_c, rv
                );
                Ok((pre, format!("{}.ok", rv), ok_ty))
            }

            Expr::Catch {
                expr: inner,
                err_var,
                body,
                ..
            } => {
                let (pi, ic, it) = self.emit_expr(inner, None)?;
                let ok_ty = match it {
                    Ty::Result(ok) => *ok,
                    other => other,
                };
                let rct = self.c_type(&Ty::Result(Box::new(ok_ty.clone())));
                let oct = self.c_type(&ok_ty);
                let rv = format!("__cr_{}", self.next_tmp());
                let outv = format!("__co_{}", self.next_tmp());
                let ev = format!("v_{}_{}", sanitize_c_ident(err_var), self.next_tmp());

                self.scopes.push(HashMap::new());
                self.scopes.last_mut().unwrap().insert(
                    err_var.clone(),
                    LocalVar {
                        c_name: ev.clone(),
                        ty: Ty::Err,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                let (bc, btail, bty) = self.emit_block(body, Some(&ok_ty))?;
                self.scopes.pop();

                let assign_tail = if let Some(bt) = btail {
                    format!("{} = {};\n", outv, self.coerce_ret(bt, &bty, &ok_ty))
                } else {
                    String::new()
                };
                let pre = format!(
                    "{}{} {} = {};\n{} {};\nif ({}.is_ok) {{\n    {} = {}.ok;\n}} else {{\n    KeelErr {} = {}.err;\n    (void){};\n{}{}}}\n",
                    pi, rct, rv, ic, oct, outv, rv, outv, rv, ev, rv, ev, bc, assign_tail
                );
                Ok((pre, outv, ok_ty))
            }

            Expr::Coalesce { left, right, .. } => {
                let (pl, lc, lt) = self.emit_expr(left, None)?;
                let inner_ty = match lt {
                    Ty::Option(i) => *i,
                    other => other,
                };
                let (pr, rc, rt) = self.emit_expr(right, Some(&inner_ty))?;
                let oct = self.c_type(&Ty::Option(Box::new(inner_ty.clone())));
                let ict = self.c_type(&inner_ty);
                let ov = format!("__opt_{}", self.next_tmp());
                let outv = format!("__coal_{}", self.next_tmp());
                let rc_c = self.coerce_ret(rc, &rt, &inner_ty);
                let pre = format!(
                    "{}{} {} = {};\n{} {};\nif ({}.is_some) {{ {} = {}.val; }} else {{ {}{} = {}; }}\n",
                    pl, oct, ov, lc, ict, outv, ov, outv, ov, pr, outv, rc_c
                );
                Ok((pre, outv, inner_ty))
            }

            Expr::With { bindings, body, .. } => {
                let mut pre = String::new();
                let mut swaps: Vec<(i32, String)> = Vec::new();
                for (cap, val) in bindings {
                    let cap_id = *self.prog.cap_ids.get(cap).unwrap_or(&1);
                    let (pv, vc, vt) = self.emit_expr(val, None)?;
                    pre.push_str(&pv);
                    let boxed = if matches!(vt, Ty::Int | Ty::Bool | Ty::Decimal) {
                        format!("(int64_t)({})", vc)
                    } else {
                        let ct = self.c_type(&vt);
                        let bv = format!("__capb_{}", self.next_tmp());
                        pre.push_str(&format!(
                            "{} *{} = ({} *)keel_alloc(sizeof({}));\n*{} = {};\n",
                            ct, bv, ct, ct, bv, vc
                        ));
                        format!("(int64_t)(intptr_t){}", bv)
                    };
                    let prev_v = format!("__cprev_{}", self.next_tmp());
                    pre.push_str(&format!(
                        "int64_t {} = keel_cap_swap({}, {});\n",
                        prev_v, cap_id, boxed
                    ));
                    swaps.push((cap_id, prev_v));
                }
                let (bc, btail, bty) = self.emit_block(body, expected)?;
                pre.push_str(&bc);
                let mut restore = String::new();
                for (cap_id, prev_v) in swaps.into_iter().rev() {
                    restore.push_str(&format!("keel_cap_swap({}, {});\n", cap_id, prev_v));
                }
                if let Some(bt) = btail {
                    let ct = self.c_type(&bty);
                    let resv = format!("__wres_{}", self.next_tmp());
                    pre.push_str(&format!("{} {} = {};\n{}", ct, resv, bt, restore));
                    Ok((pre, resv, bty))
                } else {
                    pre.push_str(&restore);
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
            }

            Expr::Scope { var, body, .. } => {
                let scv = format!("v_{}_{}", sanitize_c_ident(var), self.next_tmp());
                let mut pre = format!("KeelScope *{} = keel_scope_begin();\n", scv);
                self.scopes.push(HashMap::new());
                self.scopes.last_mut().unwrap().insert(
                    var.clone(),
                    LocalVar {
                        c_name: scv.clone(),
                        ty: Ty::Scope,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                let (bc, btail, bty) = self.emit_block(body, expected)?;
                self.scopes.pop();
                pre.push_str(&bc);
                if let Some(bt) = btail {
                    let ct = self.c_type(&bty);
                    let rv = format!("__scres_{}", self.next_tmp());
                    pre.push_str(&format!("{} {} = {};\nkeel_scope_end({});\n", ct, rv, bt, scv));
                    Ok((pre, rv, bty))
                } else {
                    pre.push_str(&format!("keel_scope_end({});\n", scv));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
            }

            Expr::TryTask {
                max_heap_mb, body, ..
            } => {
                let id = self.next_tmp();
                let env_ty = format!("__KeelTaskEnv_{}", id);
                let fn_name = format!("__keel_task_fn_{}", id);
                let vars = self.collect_visible_vars();

                let mut env_decl = format!("typedef struct {{\n");
                if vars.is_empty() {
                    env_decl.push_str("    uint8_t _empty;\n");
                } else {
                    for (_, lv) in &vars {
                        let ct = self.c_type(&lv.ty);
                        env_decl.push_str(&format!("    {} {};\n", ct, lv.c_name));
                    }
                }
                env_decl.push_str(&format!("}} {};\nstatic int64_t {}(void *__raw_env);\n", env_ty, fn_name));
                self.lifted_decls.push_str(&env_decl);

                let saved_scopes = self.scopes.clone();
                let saved_ret = self.cur_fn_ret.clone();
                let saved_fallible = self.cur_fn_fallible;
                let saved_dm = self.cur_defer_mark.clone();
                self.scopes = vec![HashMap::new()];
                let mut unpack = String::new();
                for (k, lv) in &vars {
                    let ct = self.c_type(&lv.ty);
                    unpack.push_str(&format!("    {} {} = __env->{};\n", ct, lv.c_name, lv.c_name));
                    self.scopes[0].insert(k.clone(), lv.clone());
                }
                self.cur_fn_ret = Ty::Int;
                self.cur_fn_fallible = false;
                self.cur_defer_mark = format!("__tdm_{}", id);
                let (bc, btail, bty) = self.emit_block(body, None)?;
                self.scopes = saved_scopes;
                self.cur_fn_ret = saved_ret;
                self.cur_fn_fallible = saved_fallible;
                self.cur_defer_mark = saved_dm;

                let ret_stmt = if let Some(bt) = btail {
                    if matches!(bty, Ty::Int | Ty::Bool | Ty::Decimal | Ty::Unit) {
                        format!("return (int64_t)({});", bt)
                    } else {
                        let ct = self.c_type(&bty);
                        format!(
                            "{} *__bx = ({} *)keel_alloc_global(sizeof({})); *__bx = {}; return (int64_t)(intptr_t)__bx;",
                            ct, ct, ct, bt
                        )
                    }
                } else {
                    "return 0;".to_string()
                };
                self.lifted_defs.push_str(&format!(
                    "static int64_t {}(void *__raw_env) {{\n    KeelDeferNode *__tdm_{} = keel_defer_mark();\n    (void)__tdm_{};\n    {} *__env = ({} *)__raw_env;\n    (void)__env;\n{}{}{}\n}}\n",
                    fn_name, id, id, env_ty, env_ty, unpack, bc, ret_stmt
                ));

                let mut pre = format!(
                    "{} *__tenv_{} = ({} *)keel_alloc(sizeof({}));\n",
                    env_ty, id, env_ty, env_ty
                );
                for (_, lv) in &vars {
                    pre.push_str(&format!("__tenv_{}->{} = {};\n", id, lv.c_name, lv.c_name));
                }
                let max_bytes_c = if let Some(mb) = max_heap_mb {
                    let (pm, mc, _) = self.emit_expr(mb, Some(&Ty::Int))?;
                    pre.push_str(&pm);
                    format!("((size_t)({}) * 1024ULL * 1024ULL)", mc)
                } else {
                    "(32ULL * 1024ULL * 1024ULL)".to_string()
                };
                let res_ty = Ty::Result(Box::new(bty.clone()));
                let rct = self.c_type(&res_ty);
                let ov = format!("__to_{}", id);
                let rv = format!("__tres_{}", id);
                let unbox = if matches!(bty, Ty::Int | Ty::Bool | Ty::Decimal | Ty::Unit) {
                    format!("({})({}.value)", self.c_type(&bty), ov)
                } else {
                    let ct = self.c_type(&bty);
                    format!("(*({} *)(intptr_t){}.value)", ct, ov)
                };
                pre.push_str(&format!(
                    "KeelTaskOutcome {} = keel_task_protect({}, __tenv_{}, {});\n{} {};\nif ({}.ok) {{ {}.is_ok = true; {}.ok = {}; }} else {{ {}.is_ok = false; {}.err = keel_err_http(500, KEEL_STR(\"TASK_TRAP\"), KEEL_STR(\"internal task error\"), {}.error); }}\n",
                    ov, fn_name, id, max_bytes_c, rct, rv, ov, rv, rv, unbox, rv, rv, ov
                ));
                Ok((pre, rv, res_ty))
            }

            Expr::Lambda { .. } => Ok((String::new(), "((KeelClosure){0})".to_string(), Ty::Fn(vec![], Box::new(Ty::Unit)))),

            Expr::MapLit { entries, .. } => {
                let mv = format!("__ml_{}", self.next_tmp());
                let mut pre = format!("KeelMap {} = keel_map_new({});\n", mv, entries.len().max(8));
                let mut val_ty = Ty::Str;
                for (k, v) in entries {
                    let (pk, kc, _) = self.emit_expr(k, Some(&Ty::Str))?;
                    let (pv, vc, vt) = self.emit_expr(v, None)?;
                    val_ty = vt.clone();
                    pre.push_str(&pk);
                    pre.push_str(&pv);
                    let packed = self.pack_map_val(&mut pre, &vc, &vt);
                    pre.push_str(&format!("keel_map_set(&{}, {}, {});\n", mv, kc, packed));
                }
                Ok((pre, mv, Ty::Map(Box::new(val_ty))))
            }
        }
    }

    fn emit_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        expected: Option<&Ty>,
        line: usize,
    ) -> Result<(String, String, Ty), String> {
        // 1. Built-in free functions: ok, err, Some, panic, assert, assert_eq, print, println, eprintln
        if let Expr::Ident(name, _) = callee {
            match name.as_str() {
                "ok" | "Ok" => {
                    let inner_hint = match expected {
                        Some(Ty::Result(i)) => Some((**i).clone()),
                        _ => match &self.cur_fn_ret {
                            Ty::Result(i) => Some((**i).clone()),
                            _ => None,
                        },
                    };
                    let (pa, ac, at) = if let Some(a) = args.first() {
                        self.emit_expr(&a.value, inner_hint.as_ref())?
                    } else {
                        (String::new(), "0".to_string(), Ty::Unit)
                    };
                    let target_inner = inner_hint.unwrap_or(at.clone());
                    let res_ty = Ty::Result(Box::new(target_inner.clone()));
                    let rct = self.c_type(&res_ty);
                    let ac_c = self.coerce_ret(ac, &at, &target_inner);
                    return Ok((
                        pa,
                        format!("(({}){{ .is_ok = true, .ok = ({}) }})", rct, ac_c),
                        res_ty,
                    ));
                }
                "err" | "Err" => {
                    let res_ty = expected
                        .filter(|t| matches!(t, Ty::Result(_)))
                        .cloned()
                        .unwrap_or_else(|| self.cur_fn_ret.clone());
                    let res_ty = if matches!(res_ty, Ty::Result(_)) {
                        res_ty
                    } else {
                        Ty::Result(Box::new(Ty::Int))
                    };
                    let rct = self.c_type(&res_ty);
                    let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                    let err_c = self.to_keel_err(&ac, &at);
                    return Ok((
                        pa,
                        format!("(({}){{ .is_ok = false, .err = ({}) }})", rct, err_c),
                        res_ty,
                    ));
                }
                "Some" => {
                    let inner_hint = match expected {
                        Some(Ty::Option(i)) => Some((**i).clone()),
                        Some(Ty::Result(r)) => match r.as_ref() {
                            Ty::Option(i) => Some((**i).clone()),
                            _ => None,
                        },
                        _ => None,
                    };
                    let (pa, ac, at) = self.emit_expr(&args[0].value, inner_hint.as_ref())?;
                    let target_inner = inner_hint.unwrap_or(at.clone());
                    let opt_ty = Ty::Option(Box::new(target_inner.clone()));
                    let oct = self.c_type(&opt_ty);
                    let ac_c = self.coerce_ret(ac, &at, &target_inner);
                    return Ok((
                        pa,
                        format!("(({}){{ .is_some = true, .val = ({}) }})", oct, ac_c),
                        opt_ty,
                    ));
                }
                "panic" => {
                    let (pa, ac, at) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    let s = self.val_to_str_expr(&ac, &at);
                    return Ok((format!("{}keel_trap_str({});\n", pa, s), "0".to_string(), Ty::Unit));
                }
                "assert" => {
                    let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Bool))?;
                    let msg = if args.len() > 1 {
                        let (_, mc, mt) = self.emit_expr(&args[1].value, Some(&Ty::Str))?;
                        self.val_to_str_expr(&mc, &mt)
                    } else {
                        format!("KEEL_STR(\"assertion failed at line {}\")", line)
                    };
                    return Ok((
                        format!("{}if (!({})) keel_trap_str({});\n", pa, ac, msg),
                        "0".to_string(),
                        Ty::Unit,
                    ));
                }
                "assert_eq" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, None)?;
                    let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&t1))?;
                    let cond = if t1 == Ty::Str {
                        format!("keel_str_eq({}, {})", c1, c2)
                    } else {
                        format!("(({}) == ({}))", c1, c2)
                    };
                    let s1 = self.val_to_str_expr(&c1, &t1);
                    let s2 = self.val_to_str_expr(&c2, &t1);
                    return Ok((
                        format!(
                            "{}{}if (!({})) {{\n    KeelBuf *__ab = keel_buf_new(64);\n    keel_buf_push_str(__ab, KEEL_STR(\"assert_eq failed at line {}: \"));\n    keel_buf_push_str(__ab, {});\n    keel_buf_push_str(__ab, KEEL_STR(\" != \"));\n    keel_buf_push_str(__ab, {});\n    keel_trap_str(keel_buf_finish(__ab));\n}}\n",
                            p1, p2, cond, line, s1, s2
                        ),
                        "0".to_string(),
                        Ty::Unit,
                    ));
                }
                "print" => {
                    let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                    let s = self.val_to_str_expr(&ac, &at);
                    return Ok((format!("{}keel_print({});\n", pa, s), "0".to_string(), Ty::Unit));
                }
                "println" => {
                    let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                    let s = self.val_to_str_expr(&ac, &at);
                    return Ok((format!("{}keel_println({});\n", pa, s), "0".to_string(), Ty::Unit));
                }
                "eprintln" => {
                    let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                    let s = self.val_to_str_expr(&ac, &at);
                    return Ok((format!("{}keel_eprintln({});\n", pa, s), "0".to_string(), Ty::Unit));
                }
                "str" => {
                    let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                    return Ok((pa, self.val_to_str_expr(&ac, &at), Ty::Str));
                }
                "http_err" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&Ty::Str))?;
                    let (p3, c3, _) = self.emit_expr(&args[2].value, Some(&Ty::Str))?;
                    let (p4, c4) = if args.len() > 3 {
                        let (p, c, _) = self.emit_expr(&args[3].value, Some(&Ty::Str))?;
                        (p, c)
                    } else {
                        (String::new(), c3.clone())
                    };
                    return Ok((
                        format!("{}{}{}{}", p1, p2, p3, p4),
                        format!("keel_err_http((int32_t)({}), {}, {}, {})", c1, c2, c3, c4),
                        Ty::Err,
                    ));
                }
                _ => {}
            }

            // Local/imported function call
            if let Some(fn_cn) = self.fn_lookup.get(&(self.cur_mod, name.clone())).cloned() {
                if let Some(sig) = self.fns.get(&fn_cn).cloned() {
                    return self.emit_direct_call(&sig, args);
                }
            }
        }

        // 2. Method / static / module / enum constructor call: obj.method(args)
        if let Expr::Field { obj, field, .. } = callee {
            if let Expr::Ident(base, _) = obj.as_ref() {
                // Static constructors on built-in types
                match (base.as_str(), field.as_str()) {
                    ("List", "new") => {
                        let ety = match expected {
                            Some(Ty::List(e)) => (**e).clone(),
                            _ => Ty::Int,
                        };
                        let ect = self.c_type(&ety);
                        return Ok((
                            String::new(),
                            format!("keel_list_new((int32_t)sizeof({}), 8)", ect),
                            Ty::List(Box::new(ety)),
                        ));
                    }
                    ("Map", "new") => {
                        let vty = match expected {
                            Some(Ty::Map(v)) => (**v).clone(),
                            _ => Ty::Str,
                        };
                        return Ok((String::new(), "keel_map_new(16)".to_string(), Ty::Map(Box::new(vty))));
                    }
                    ("Buf", "new") => {
                        return Ok((String::new(), "keel_buf_new(128)".to_string(), Ty::Buf));
                    }
                    ("Secret", "new") => {
                        let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                        let st = Ty::Secret(Box::new(at));
                        let sct = self.c_type(&st);
                        return Ok((pa, format!("(({}){{ ._val = ({}) }})", sct, ac), st));
                    }
                    ("Box", "new") => {
                        let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                        let ct = self.c_type(&at);
                        let bv = format!("__box_{}", self.next_tmp());
                        let pre = format!(
                            "{}{} *{} = ({} *)keel_alloc(sizeof({}));\n*{} = {};\n",
                            pa, ct, bv, ct, ct, bv, ac
                        );
                        return Ok((pre, bv, Ty::Boxed(Box::new(at))));
                    }
                    ("Shared", "new") => {
                        let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                        let ct = self.c_type(&at);
                        let sv = format!("__sh_{}", self.next_tmp());
                        let mut pre = format!(
                            "{}{} *{} = ({} *)keel_shared_alloc(sizeof({}));\n*{} = {};\n",
                            pa, ct, sv, ct, ct, sv, ac
                        );
                        if at == Ty::Str {
                            pre.push_str(&format!("*{} = keel_str_persist(*{});\n", sv, sv));
                        } else if let Ty::Struct(ref scn) = at {
                            if let Some(si) = self.structs.get(scn).cloned() {
                                for (fname, fty, _, _) in &si.fields {
                                    if *fty == Ty::Str {
                                        let sfn = sanitize_c_ident(fname);
                                        pre.push_str(&format!(
                                            "{}->{} = keel_str_persist({}->{});\n",
                                            sv, sfn, sv, sfn
                                        ));
                                    }
                                }
                            }
                        }
                        return Ok((pre, sv, Ty::Shared(Box::new(at))));
                    }
                    ("Shared", "null") => {
                        let inner = match expected {
                            Some(Ty::Shared(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        let ct = self.c_type(&inner);
                        return Ok((
                            String::new(),
                            format!("(({} *)NULL)", ct),
                            Ty::Shared(Box::new(inner)),
                        ));
                    }
                    ("Shared", "from_handle") => {
                        let inner = match expected {
                            Some(Ty::Shared(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        let ct = self.c_type(&inner);
                        let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        return Ok((
                            pa,
                            format!("(({} *)(intptr_t)({}))", ct, ac),
                            Ty::Shared(Box::new(inner)),
                        ));
                    }
                    ("SharedVec", "new") => {
                        let inner = match expected {
                            Some(Ty::SharedVec(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        return Ok((
                            String::new(),
                            "keel_intvec_new()".to_string(),
                            Ty::SharedVec(Box::new(inner)),
                        ));
                    }
                    ("SharedVec", "null") => {
                        let inner = match expected {
                            Some(Ty::SharedVec(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        return Ok((
                            String::new(),
                            "0LL".to_string(),
                            Ty::SharedVec(Box::new(inner)),
                        ));
                    }
                    ("SharedMap", "new") => {
                        let inner = match expected {
                            Some(Ty::SharedMap(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        return Ok((
                            String::new(),
                            "keel_strmap_new()".to_string(),
                            Ty::SharedMap(Box::new(inner)),
                        ));
                    }
                    ("SharedMap", "null") => {
                        let inner = match expected {
                            Some(Ty::SharedMap(t)) => (**t).clone(),
                            _ => Ty::Int,
                        };
                        return Ok((
                            String::new(),
                            "0LL".to_string(),
                            Ty::SharedMap(Box::new(inner)),
                        ));
                    }
                    ("Decimal", "from_int") => {
                        let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        return Ok((pa, format!("(({}) * 1000000LL)", ac), Ty::Decimal));
                    }
                    ("Decimal", "from_cents") => {
                        let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        return Ok((pa, format!("(({}) * 10000LL)", ac), Ty::Decimal));
                    }
                    ("Decimal", "parse") => {
                        let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                        let ov = format!("__dpok_{}", self.next_tmp());
                        let dv = format!("__dpv_{}", self.next_tmp());
                        let pre = format!(
                            "{}bool {} = false;\ndouble {} = keel_str_to_float({}, &{});\n",
                            pa, ov, dv, ac, ov
                        );
                        return Ok((pre, format!("(int64_t)llround({} * 1000000.0)", dv), Ty::Decimal));
                    }
                    ("Cap", "get_int") => {
                        let cap_name = match &args[0].value {
                            Expr::Str(s) => s.clone(),
                            _ => "Db".to_string(),
                        };
                        let cid = *self.prog.cap_ids.get(&cap_name).unwrap_or(&1);
                        return Ok((String::new(), format!("keel_cap_get({})", cid), Ty::Int));
                    }
                    ("Cap", "has") => {
                        let cap_name = match &args[0].value {
                            Expr::Str(s) => s.clone(),
                            _ => "Db".to_string(),
                        };
                        let cid = *self.prog.cap_ids.get(&cap_name).unwrap_or(&1);
                        return Ok((String::new(), format!("keel_cap_has({})", cid), Ty::Bool));
                    }
                    _ => {}
                }

                // Module function call: mod.fn(...)
                if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, base.clone())) {
                    if let Some(fn_cn) = self.fn_lookup.get(&(target_mod, field.clone())).cloned() {
                        if let Some(sig) = self.fns.get(&fn_cn).cloned() {
                            return self.emit_direct_call(&sig, args);
                        }
                    }
                }

                // Static method or schema method on local Type: CreateOrderReq.from_json(raw)
                if let Some((tcn, is_enum)) = self.type_lookup.get(&(self.cur_mod, base.clone())).cloned() {
                    if is_enum {
                        if let Some(ei) = self.enums.get(&tcn).cloned() {
                            if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                return self.emit_enum_ctor(&ei, v, args);
                            }
                        }
                    }
                    if let Some(sig) = self.methods.get(&(tcn.clone(), field.clone())).cloned() {
                        return self.emit_direct_call(&sig, args);
                    }
                }
            }

            // Qualified Type static/enum call: mod.Type.method(...) or mod.Enum.Variant(...)
            if let Expr::Field { obj: m_obj, field: t_name, .. } = obj.as_ref() {
                if let Expr::Ident(m_alias, _) = m_obj.as_ref() {
                    if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_alias.clone())) {
                        if let Some((tcn, is_enum)) = self.type_lookup.get(&(target_mod, t_name.clone())).cloned() {
                            if is_enum {
                                if let Some(ei) = self.enums.get(&tcn).cloned() {
                                    if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                        return self.emit_enum_ctor(&ei, v, args);
                                    }
                                }
                            }
                            if let Some(sig) = self.methods.get(&(tcn.clone(), field.clone())).cloned() {
                                return self.emit_direct_call(&sig, args);
                            }
                        }
                    }
                }
            }

            // Instance method call: recv.method(args)
            let (po, oc, ot) = self.emit_expr(obj, None)?;
            return self.emit_method_call(po, oc, ot, field, args, expected);
        }

        Err(format!(
            "{}:{}: unsupported call target {:?}",
            self.prog.modules[self.cur_mod].file.path, line, callee
        ))
    }

    fn emit_enum_ctor(
        &mut self,
        ei: &EnumInfo,
        v: &EnumVariantInfo,
        args: &[CallArg],
    ) -> Result<(String, String, Ty), String> {
        let ev = format!("__en_{}", self.next_tmp());
        let mut pre = format!("{} {};\nmemset(&{}, 0, sizeof({}));\n{}.tag = {};\n", ei.c_name, ev, ev, ev, ev, v.tag);
        for (i, a) in args.iter().enumerate() {
            let (fname, fty) = if let Some(ref an) = a.name {
                v.fields
                    .iter()
                    .find(|(n, _, _)| n == an)
                    .map(|(n, t, _)| (n.clone(), t.clone()))
                    .unwrap_or_else(|| (format!("_{}", i), Ty::Int))
            } else {
                v.fields
                    .get(i)
                    .map(|(n, t, _)| (n.clone(), t.clone()))
                    .unwrap_or_else(|| (format!("_{}", i), Ty::Int))
            };
            let (pa, ac, at) = self.emit_expr(&a.value, Some(&fty))?;
            pre.push_str(&pa);
            let coerced = self.coerce_ret(ac, &at, &fty);
            pre.push_str(&format!("{}.data.v_{}.{} = {};\n", ev, v.name, fname, coerced));
        }
        Ok((pre, ev, Ty::Enum(ei.c_name.clone())))
    }

    fn emit_direct_call(&mut self, sig: &FnSig, args: &[CallArg]) -> Result<(String, String, Ty), String> {
        let mut pre = String::new();
        let mut c_args = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let expected = sig.params.get(i).map(|(_, t, _, _)| t);
            let (pa, ac, at) = self.emit_expr(&a.value, expected)?;
            pre.push_str(&pa);
            let coerced = if let Some(exp) = expected {
                self.coerce_ret(ac, &at, exp)
            } else {
                ac
            };
            c_args.push(coerced);
        }
        let call_c = format!("{}({})", sig.c_name, c_args.join(", "));
        if sig.is_extern && sig.ret == Ty::Unit {
            pre.push_str(&format!("    {};\n", call_c));
            return Ok((pre, "0".to_string(), Ty::Unit));
        }
        Ok((pre, call_c, sig.ret.clone()))
    }

    fn emit_method_call(
        &mut self,
        mut pre: String,
        oc: String,
        ot: Ty,
        method: &str,
        args: &[CallArg],
        _expected: Option<&Ty>,
    ) -> Result<(String, String, Ty), String> {
        // User impl methods
        if let Ty::Struct(ref cn) | Ty::Enum(ref cn) = ot {
            if let Some(sig) = self.methods.get(&(cn.clone(), method.to_string())).cloned() {
                let mut c_args = Vec::new();
                let self_is_mut = sig.params.first().map(|(_, _, m, _)| *m).unwrap_or(false);
                if self_is_mut {
                    c_args.push(format!("&({})", oc));
                } else {
                    c_args.push(oc);
                }
                for (i, a) in args.iter().enumerate() {
                    let expected = sig.params.get(i + 1).map(|(_, t, _, _)| t);
                    let (pa, ac, at) = self.emit_expr(&a.value, expected)?;
                    pre.push_str(&pa);
                    let coerced = if let Some(exp) = expected {
                        self.coerce_ret(ac, &at, exp)
                    } else {
                        ac
                    };
                    c_args.push(coerced);
                }
                return Ok((pre, format!("{}({})", sig.c_name, c_args.join(", ")), sig.ret.clone()));
            }
        }

        // Built-in methods by receiver type
        match ot {
            Ty::Str => match method {
                "len" => Ok((pre, format!("({}).len", oc), Ty::Int)),
                "is_empty" => Ok((pre, format!("(({}).len == 0)", oc), Ty::Bool)),
                "slice" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    Ok((pre, format!("keel_str_slice({}, {}, {})", oc, c1, c2), Ty::Str))
                }
                "byte_at" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_byte_at({}, {})", oc, c1), Ty::Byte))
                }
                "contains" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("(keel_str_index_of({}, {}, 0) >= 0)", oc, c1), Ty::Bool))
                }
                "index_of" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    let from_c = if args.len() > 1 {
                        let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                        pre.push_str(&p2);
                        c2
                    } else {
                        "0LL".to_string()
                    };
                    Ok((pre, format!("keel_str_index_of({}, {}, {})", oc, c1, from_c), Ty::Int))
                }
                "starts_with" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_starts_with({}, {})", oc, c1), Ty::Bool))
                }
                "ends_with" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_ends_with({}, {})", oc, c1), Ty::Bool))
                }
                "trim" => Ok((pre, format!("keel_str_trim({})", oc), Ty::Str)),
                "to_lower" => Ok((pre, format!("keel_str_to_lower({})", oc), Ty::Str)),
                "to_upper" => Ok((pre, format!("keel_str_to_upper({})", oc), Ty::Str)),
                "replace" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    Ok((pre, format!("keel_str_replace({}, {}, {})", oc, c1, c2), Ty::Str))
                }
                "split" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_split({}, {})", oc, c1), Ty::List(Box::new(Ty::Str))))
                }
                "to_int" => {
                    let okv = format!("__iok_{}", self.next_tmp());
                    let iv = format!("__iv_{}", self.next_tmp());
                    let opt_ty = Ty::Option(Box::new(Ty::Int));
                    let oct = self.c_type(&opt_ty);
                    pre.push_str(&format!(
                        "bool {} = false;\nint64_t {} = keel_str_to_int({}, &{});\n",
                        okv, iv, oc, okv
                    ));
                    Ok((
                        pre,
                        format!("(({}){{ .is_some = {}, .val = {} }})", oct, okv, iv),
                        opt_ty,
                    ))
                }
                "to_float" => {
                    let okv = format!("__fok_{}", self.next_tmp());
                    let fv = format!("__fv_{}", self.next_tmp());
                    let opt_ty = Ty::Option(Box::new(Ty::Float));
                    let oct = self.c_type(&opt_ty);
                    pre.push_str(&format!(
                        "bool {} = false;\ndouble {} = keel_str_to_float({}, &{});\n",
                        okv, fv, oc, okv
                    ));
                    Ok((
                        pre,
                        format!("(({}){{ .is_some = {}, .val = {} }})", oct, okv, fv),
                        opt_ty,
                    ))
                }
                _ => Err(format!("unknown String method '{}'", method)),
            },

            Ty::Buf => match method {
                "push" | "push_str" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, None)?;
                    pre.push_str(&p1);
                    let s = self.val_to_str_expr(&c1, &t1);
                    pre.push_str(&format!("keel_buf_push_str({}, {});\n", oc, s));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "push_byte" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_buf_push_byte({}, (uint8_t)({}));\n", oc, c1));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "push_int" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_buf_push_int({}, {});\n", oc, c1));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "len" => Ok((pre, format!("(({})->len)", oc), Ty::Int)),
                "clear" => {
                    pre.push_str(&format!("({})->len = 0;\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "finish" => Ok((pre, format!("keel_buf_finish({})", oc), Ty::Str)),
                _ => Err(format!("unknown Buf method '{}'", method)),
            },

            Ty::List(elem_ty) => match method {
                "len" => Ok((pre, format!("keel_list_len({})", oc), Ty::Int)),
                "is_empty" => Ok((pre, format!("(keel_list_len({}) == 0)", oc), Ty::Bool)),
                "push" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&elem_ty))?;
                    pre.push_str(&p1);
                    let ect = self.c_type(&elem_ty);
                    let ev = format!("__pe_{}", self.next_tmp());
                    let coerced = self.coerce_ret(c1, &t1, &elem_ty);
                    pre.push_str(&format!(
                        "{} {} = {};\nkeel_list_push(&{}, &{});\n",
                        ect, ev, coerced, oc, ev
                    ));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "get" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    let ect = self.c_type(&elem_ty);
                    Ok((
                        pre,
                        format!("(*({} *)keel_list_get_ptr({}, {}))", ect, oc, c1),
                        *elem_ty,
                    ))
                }
                "set" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, Some(&elem_ty))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let ect = self.c_type(&elem_ty);
                    let ev = format!("__se_{}", self.next_tmp());
                    let coerced = self.coerce_ret(c2, &t2, &elem_ty);
                    pre.push_str(&format!(
                        "{} {} = {};\nkeel_list_set(&{}, {}, &{});\n",
                        ect, ev, coerced, oc, c1, ev
                    ));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "pop" => {
                    let ect = self.c_type(&elem_ty);
                    let pv = format!("__pop_{}", self.next_tmp());
                    pre.push_str(&format!("{} {};\nkeel_list_pop(&{}, &{});\n", ect, pv, oc, pv));
                    Ok((pre, pv, *elem_ty))
                }
                "join" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_list_join({}, {})", oc, c1), Ty::Str))
                }
                _ => Err(format!("unknown List method '{}'", method)),
            },

            Ty::Map(val_ty) => match method {
                "len" => Ok((pre, format!("keel_map_len({})", oc), Ty::Int)),
                "has" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_map_has({}, {})", oc, c1), Ty::Bool))
                }
                "set" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, Some(&val_ty))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let coerced = self.coerce_ret(c2, &t2, &val_ty);
                    let packed = self.pack_map_val(&mut pre, &coerced, &val_ty);
                    pre.push_str(&format!("keel_map_set(&{}, {}, {});\n", oc, c1, packed));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "get" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    let opt_ty = Ty::Option(val_ty.clone());
                    let oct = self.c_type(&opt_ty);
                    let rawv = format!("__mr_{}", self.next_tmp());
                    let fv = format!("__mf_{}", self.next_tmp());
                    let outv = format!("__mo_{}", self.next_tmp());
                    let unpacked = self.unpack_map_val(&rawv, &val_ty);
                    pre.push_str(&format!(
                        "int64_t {} = 0;\nbool {} = keel_map_get({}, {}, &{});\n{} {};\nif ({}) {{ {}.is_some = true; {}.val = {}; }} else {{ {}.is_some = false; }}\n",
                        rawv, fv, oc, c1, rawv, oct, outv, fv, outv, outv, unpacked, outv
                    ));
                    Ok((pre, outv, opt_ty))
                }
                "remove" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_map_remove(&{}, {})", oc, c1), Ty::Bool))
                }
                "keys" => Ok((pre, format!("keel_map_keys({})", oc), Ty::List(Box::new(Ty::Str)))),
                _ => Err(format!("unknown Map method '{}'", method)),
            },

            Ty::Option(inner) => match method {
                "is_some" => Ok((pre, format!("({}).is_some", oc), Ty::Bool)),
                "is_none" => Ok((pre, format!("(!({}).is_some)", oc), Ty::Bool)),
                "unwrap" => {
                    let ov = format!("__ou_{}", self.next_tmp());
                    let oct = self.c_type(&Ty::Option(inner.clone()));
                    pre.push_str(&format!(
                        "{} {} = {};\nif (!{}.is_some) keel_trap(\"unwrap on None\");\n",
                        oct, ov, oc, ov
                    ));
                    Ok((pre, format!("{}.val", ov), *inner))
                }
                "unwrap_or" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&inner))?;
                    pre.push_str(&p1);
                    let ov = format!("__ouo_{}", self.next_tmp());
                    let oct = self.c_type(&Ty::Option(inner.clone()));
                    pre.push_str(&format!("{} {} = {};\n", oct, ov, oc));
                    Ok((pre, format!("({}.is_some ? {}.val : ({}))", ov, ov, c1), *inner))
                }
                _ => Err(format!("unknown Option method '{}'", method)),
            },

            Ty::Result(inner) => match method {
                "is_ok" => Ok((pre, format!("({}).is_ok", oc), Ty::Bool)),
                "is_err" => Ok((pre, format!("(!({}).is_ok)", oc), Ty::Bool)),
                "unwrap" => {
                    let rv = format!("__ru_{}", self.next_tmp());
                    let rct = self.c_type(&Ty::Result(inner.clone()));
                    pre.push_str(&format!(
                        "{} {} = {};\nif (!{}.is_ok) keel_trap_str({}.err.internal_msg);\n",
                        rct, rv, oc, rv, rv
                    ));
                    Ok((pre, format!("{}.ok", rv), *inner))
                }
                "error" => Ok((pre, format!("({}).err", oc), Ty::Err)),
                _ => Err(format!("unknown Result method '{}'", method)),
            },

            Ty::Secret(inner) => match method {
                "expose" => Ok((pre, format!("({})._val", oc), *inner)),
                "to_string" => Ok((pre, "KEEL_STR(\"[REDACTED]\")".to_string(), Ty::Str)),
                _ => Err(format!("unknown Secret method '{}'", method)),
            },

            Ty::Boxed(inner) => match method {
                "unbox" => Ok((pre, format!("(*({}))", oc), *inner)),
                _ => Err(format!("unknown Box method '{}'", method)),
            },

            Ty::Shared(inner) => match method {
                "handle" => Ok((pre, format!("((int64_t)(intptr_t)({}))", oc), Ty::Int)),
                "is_null" => Ok((pre, format!("(({}) == NULL)", oc), Ty::Bool)),
                "get" => Ok((pre, format!("(*({}))", oc), *inner)),
                "retain" => {
                    pre.push_str(&format!("keel_shared_retain({});\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "free" | "release" => {
                    let fv = format!("__sf_{}", self.next_tmp());
                    let ct = self.c_type(&inner);
                    if method == "release" {
                        pre.push_str(&format!("{} *{} = {};\nif (keel_shared_dec({})) {{\n", ct, fv, oc, fv));
                    } else {
                        pre.push_str(&format!("{} *{} = {};\nif ({} != NULL) {{\n", ct, fv, oc, fv));
                    }
                    self.emit_shared_owned_cleanup(&fv, &inner, &mut pre);
                    pre.push_str(&format!("    keel_shared_free_raw({});\n}}\n", fv));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                _ => {
                    if let Ty::Struct(ref cn) | Ty::Enum(ref cn) = inner.as_ref() {
                        if let Some(sig) = self.methods.get(&(cn.clone(), method.to_string())).cloned() {
                            let mut c_args = Vec::new();
                            let self_is_mut = sig.params.first().map(|(_, _, m, _)| *m).unwrap_or(false);
                            if self_is_mut {
                                c_args.push(oc);
                            } else {
                                c_args.push(format!("(*({}))", oc));
                            }
                            for (i, a) in args.iter().enumerate() {
                                let expected = sig.params.get(i + 1).map(|(_, t, _, _)| t);
                                let (pa, ac, at) = self.emit_expr(&a.value, expected)?;
                                pre.push_str(&pa);
                                let coerced = if let Some(exp) = expected {
                                    self.coerce_ret(ac, &at, exp)
                                } else {
                                    ac
                                };
                                c_args.push(coerced);
                            }
                            return Ok((pre, format!("{}({})", sig.c_name, c_args.join(", ")), sig.ret.clone()));
                        }
                    }
                    Err(format!("unknown Shared method '{}'", method))
                }
            },

            Ty::SharedVec(inner) => match method {
                "is_null" => Ok((pre, format!("(({}) == 0)", oc), Ty::Bool)),
                "is_empty" => Ok((pre, format!("(keel_intvec_len({}) == 0)", oc), Ty::Bool)),
                "len" => Ok((pre, format!("keel_intvec_len({})", oc), Ty::Int)),
                "get" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    let raw = format!("keel_intvec_get({}, {})", oc, c1);
                    let unpacked = self.unpack_shared_i64(&raw, &inner);
                    Ok((pre, unpacked, *inner))
                }
                "set" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, Some(&inner))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let packed = self.pack_shared_i64(&c2, &t2);
                    pre.push_str(&format!("keel_intvec_set({}, {}, {});\n", oc, c1, packed));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "push" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&inner))?;
                    pre.push_str(&p1);
                    let packed = self.pack_shared_i64(&c1, &t1);
                    pre.push_str(&format!("keel_intvec_push({}, {});\n", oc, packed));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "remove_swap" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_intvec_remove_swap({}, {});\n", oc, c1));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "remove_val" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&inner))?;
                    pre.push_str(&p1);
                    let packed = self.pack_shared_i64(&c1, &t1);
                    Ok((pre, format!("keel_intvec_remove_val({}, {})", oc, packed), Ty::Bool))
                }
                "clear" => {
                    pre.push_str(&format!("keel_intvec_clear({});\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "free" => {
                    pre.push_str(&format!("keel_intvec_free({});\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                _ => Err(format!("unknown SharedVec method '{}'", method)),
            },

            Ty::SharedMap(inner) => match method {
                "is_null" => Ok((pre, format!("(({}) == 0)", oc), Ty::Bool)),
                "is_empty" => Ok((pre, format!("(keel_strmap_len({}) == 0)", oc), Ty::Bool)),
                "len" => Ok((pre, format!("keel_strmap_len({})", oc), Ty::Int)),
                "has" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_strmap_has({}, {})", oc, c1), Ty::Bool))
                }
                "get" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    let raw = format!("keel_strmap_get({}, {}, 0LL)", oc, c1);
                    let unpacked = self.unpack_shared_i64(&raw, &inner);
                    Ok((pre, unpacked, *inner))
                }
                "get_or" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, Some(&inner))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let def_packed = self.pack_shared_i64(&c2, &t2);
                    let raw = format!("keel_strmap_get({}, {}, {})", oc, c1, def_packed);
                    let unpacked = self.unpack_shared_i64(&raw, &inner);
                    Ok((pre, unpacked, *inner))
                }
                "set" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, Some(&inner))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let packed = self.pack_shared_i64(&c2, &t2);
                    pre.push_str(&format!("keel_strmap_set({}, {}, {});\n", oc, c1, packed));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "del" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_strmap_del({}, {});\n", oc, c1));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "free" => {
                    pre.push_str(&format!("keel_strmap_free({});\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                _ => Err(format!("unknown SharedMap method '{}'", method)),
            },

            Ty::Decimal => match method {
                "to_string" => Ok((pre, format!("keel_decimal_to_str({})", oc), Ty::Str)),
                "raw" => Ok((pre, oc, Ty::Int)),
                _ => Err(format!("unknown Decimal method '{}'", method)),
            },

            Ty::Int | Ty::Float | Ty::Bool | Ty::Byte => match method {
                "to_string" => Ok((pre, self.val_to_str_expr(&oc, &ot), Ty::Str)),
                _ => Err(format!("unknown primitive method '{}'", method)),
            },

            Ty::Scope => match method {
                "spawn" => {
                    // Lift zero-arg lambda `|| body` into a KeelTaskFn!
                    let lam_body = match &args[0].value {
                        Expr::Lambda { body, .. } => body.as_ref(),
                        other => other,
                    };
                    let id = self.next_tmp();
                    let env_ty = format!("__KeelSpawnEnv_{}", id);
                    let fn_name = format!("__keel_spawn_fn_{}", id);
                    let vars = self.collect_visible_vars();

                    let mut env_decl = format!("typedef struct {{\n");
                    if vars.is_empty() {
                        env_decl.push_str("    uint8_t _empty;\n");
                    } else {
                        for (_, lv) in &vars {
                            if lv.ty != Ty::Scope {
                                let ct = self.c_type(&lv.ty);
                                env_decl.push_str(&format!("    {} {};\n", ct, lv.c_name));
                            }
                        }
                    }
                    env_decl.push_str(&format!("}} {};\nstatic int64_t {}(void *__raw_env);\n", env_ty, fn_name));
                    self.lifted_decls.push_str(&env_decl);

                    let saved_scopes = self.scopes.clone();
                    let saved_ret = self.cur_fn_ret.clone();
                    let saved_fallible = self.cur_fn_fallible;
                    let saved_dm = self.cur_defer_mark.clone();
                    self.scopes = vec![HashMap::new()];
                    let mut unpack = String::new();
                    for (k, lv) in &vars {
                        if lv.ty != Ty::Scope {
                            let ct = self.c_type(&lv.ty);
                            unpack.push_str(&format!("    {} {} = __env->{};\n", ct, lv.c_name, lv.c_name));
                            self.scopes[0].insert(k.clone(), lv.clone());
                        }
                    }
                    self.cur_fn_ret = Ty::Int;
                    self.cur_fn_fallible = false;
                    self.cur_defer_mark = format!("__sdm_{}", id);
                    let (pb, eb, bty) = self.emit_expr(lam_body, None)?;
                    self.scopes = saved_scopes;
                    self.cur_fn_ret = saved_ret;
                    self.cur_fn_fallible = saved_fallible;
                    self.cur_defer_mark = saved_dm;

                    let ret_stmt = if matches!(bty, Ty::Int | Ty::Bool | Ty::Decimal | Ty::Unit) {
                        format!("return (int64_t)({});", eb)
                    } else {
                        let ct = self.c_type(&bty);
                        format!(
                            "{} *__bx = ({} *)keel_alloc_global(sizeof({})); *__bx = {}; return (int64_t)(intptr_t)__bx;",
                            ct, ct, ct, eb
                        )
                    };
                    self.lifted_defs.push_str(&format!(
                        "static int64_t {}(void *__raw_env) {{\n    KeelDeferNode *__sdm_{} = keel_defer_mark();\n    (void)__sdm_{};\n    {} *__env = ({} *)__raw_env;\n    (void)__env;\n{}{}{}\n}}\n",
                        fn_name, id, id, env_ty, env_ty, unpack, pb, ret_stmt
                    ));

                    pre.push_str(&format!(
                        "{} *__senv_{} = ({} *)keel_alloc_global(sizeof({}));\n",
                        env_ty, id, env_ty, env_ty
                    ));
                    for (_, lv) in &vars {
                        if lv.ty != Ty::Scope {
                            pre.push_str(&format!("__senv_{}->{} = {};\n", id, lv.c_name, lv.c_name));
                        }
                    }
                    Ok((
                        pre,
                        format!("keel_scope_spawn({}, {}, __senv_{})", oc, fn_name, id),
                        Ty::JoinHandle(Box::new(bty)),
                    ))
                }
                _ => Err(format!("unknown Scope method '{}'", method)),
            },

            Ty::JoinHandle(inner) => match method {
                "await" => {
                    let ov = format!("__jh_{}", self.next_tmp());
                    pre.push_str(&format!(
                        "KeelTaskOutcome {} = keel_scope_await({});\nif (!{}.ok) keel_trap_str({}.error);\n",
                        ov, oc, ov, ov
                    ));
                    if matches!(*inner, Ty::Int | Ty::Bool | Ty::Decimal | Ty::Unit) {
                        let ct = self.c_type(&inner);
                        Ok((pre, format!("({})({}.value)", ct, ov), *inner))
                    } else {
                        let ct = self.c_type(&inner);
                        Ok((pre, format!("(*({} *)(intptr_t){}.value)", ct, ov), *inner))
                    }
                }
                _ => Err(format!("unknown JoinHandle method '{}'", method)),
            },

            _ => Err(format!("unknown method '{}' on type {:?}", method, ot)),
        }
    }

    fn emit_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        expected: Option<&Ty>,
    ) -> Result<(String, String, Ty), String> {
        let (ps, sc, st) = self.emit_expr(scrutinee, None)?;
        let sct = self.c_type(&st);
        let sv = format!("__ms_{}", self.next_tmp());
        let mut pre = format!("{}{} {} = {};\n", ps, sct, sv, sc);

        let mut arm_codes = Vec::new();
        let mut res_ty = expected.cloned().unwrap_or(Ty::Unit);
        let mut has_value = false;

        for arm in arms {
            self.scopes.push(HashMap::new());
            let (cond, bind_code) = self.emit_pattern_match(&sv, &st, &arm.pat)?;
            let (pa, ac, at) = self.emit_expr(&arm.body, expected)?;
            self.scopes.pop();
            if at != Ty::Unit && at != Ty::Unknown {
                if !has_value && expected.is_none() {
                    res_ty = at.clone();
                }
                has_value = true;
            }
            arm_codes.push((cond, bind_code, pa, ac, at));
        }

        if has_value || expected.map(|e| *e != Ty::Unit).unwrap_or(false) {
            let rct = self.c_type(&res_ty);
            let mv = format!("__mr_{}", self.next_tmp());
            pre.push_str(&format!("{} {};\nmemset(&{}, 0, sizeof({}));\n", rct, mv, mv, mv));
            for (idx, (cond, bind, pa, ac, at)) in arm_codes.into_iter().enumerate() {
                let kw = if idx == 0 { "if" } else { "else if" };
                let val_c = self.coerce_ret(ac, &at, &res_ty);
                pre.push_str(&format!(
                    "{} ({}) {{\n{}{}{} = {};\n}}\n",
                    kw, cond, bind, pa, mv, val_c
                ));
            }
            Ok((pre, mv, res_ty))
        } else {
            for (idx, (cond, bind, pa, ac, _)) in arm_codes.into_iter().enumerate() {
                let kw = if idx == 0 { "if" } else { "else if" };
                pre.push_str(&format!(
                    "{} ({}) {{\n{}{}(void)({});\n}}\n",
                    kw, cond, bind, pa, ac
                ));
            }
            Ok((pre, "0".to_string(), Ty::Unit))
        }
    }

    fn emit_pattern_match(
        &mut self,
        sv: &str,
        st: &Ty,
        pat: &Pattern,
    ) -> Result<(String, String), String> {
        match pat {
            Pattern::Wildcard => Ok(("true".to_string(), String::new())),
            Pattern::Int(v) => Ok((format!("({} == {}LL)", sv, v), String::new())),
            Pattern::Bool(b) => Ok((format!("({} == {})", sv, b), String::new())),
            Pattern::Str(s) => Ok((
                format!("keel_str_eq({}, KEEL_STR(\"{}\"))", sv, escape_c_str(s)),
                String::new(),
            )),
            Pattern::Ident(name) => {
                let vn = format!("v_{}_{}", sanitize_c_ident(name), self.next_tmp());
                let ct = self.c_type(st);
                self.scopes.last_mut().unwrap().insert(
                    name.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: st.clone(),
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                Ok(("true".to_string(), format!("{} {} = {};\n", ct, vn, sv)))
            }
            Pattern::Some(b) => {
                let inner = match st {
                    Ty::Option(i) => (**i).clone(),
                    _ => Ty::Int,
                };
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                let ct = self.c_type(&inner);
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: inner,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                Ok((format!("{}.is_some", sv), format!("{} {} = {}.val;\n", ct, vn, sv)))
            }
            Pattern::None => Ok((format!("(!{}.is_some)", sv), String::new())),
            Pattern::Ok(b) => {
                let inner = match st {
                    Ty::Result(i) => (**i).clone(),
                    _ => Ty::Int,
                };
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                let ct = self.c_type(&inner);
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: inner,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                Ok((format!("{}.is_ok", sv), format!("{} {} = {}.ok;\n", ct, vn, sv)))
            }
            Pattern::Err(b) => {
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: Ty::Err,
                        is_mut: false,
                        is_ptr: false,
                    },
                );
                Ok((format!("(!{}.is_ok)", sv), format!("KeelErr {} = {}.err;\n", vn, sv)))
            }
            Pattern::Enum {
                variant, bindings, ..
            } => {
                if let Ty::Enum(ecn) = st {
                    if let Some(ei) = self.enums.get(ecn).cloned() {
                        if let Some(v) = ei.variants.iter().find(|v| v.name == *variant) {
                            let mut bind = String::new();
                            for (idx, bname) in bindings.iter().enumerate() {
                                if bname == "_" {
                                    continue;
                                }
                                if let Some((fname, fty, _)) = v.fields.get(idx) {
                                    let vn = format!("v_{}_{}", sanitize_c_ident(bname), self.next_tmp());
                                    let ct = self.c_type(fty);
                                    self.scopes.last_mut().unwrap().insert(
                                        bname.clone(),
                                        LocalVar {
                                            c_name: vn.clone(),
                                            ty: fty.clone(),
                                            is_mut: false,
                                            is_ptr: false,
                                        },
                                    );
                                    bind.push_str(&format!(
                                        "{} {} = {}.data.v_{}.{};\n",
                                        ct, vn, sv, v.name, fname
                                    ));
                                }
                            }
                            return Ok((format!("({}.tag == {})", sv, v.tag), bind));
                        }
                    }
                }
                Ok(("false".to_string(), String::new()))
            }
        }
    }

    fn resolve_struct_cname(&self, name: &str) -> Result<String, String> {
        if let Some((m_part, s_part)) = name.split_once('.') {
            if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_part.to_string())) {
                if let Some((cn, false)) = self.type_lookup.get(&(target_mod, s_part.to_string())) {
                    return Ok(cn.clone());
                }
            }
        }
        if let Some((cn, false)) = self.type_lookup.get(&(self.cur_mod, name.to_string())) {
            return Ok(cn.clone());
        }
        Err(format!("unknown struct or schema '{}'", name))
    }

    fn val_to_str_expr(&self, expr_c: &str, ty: &Ty) -> String {
        match ty {
            Ty::Str => expr_c.to_string(),
            Ty::Int => format!("keel_str_from_int({})", expr_c),
            Ty::Float => format!("keel_str_from_float({})", expr_c),
            Ty::Decimal => format!("keel_decimal_to_str({})", expr_c),
            Ty::Bool => format!("keel_str_from_bool({})", expr_c),
            Ty::Byte => format!("keel_str_from_byte({})", expr_c),
            Ty::Secret(_) => "KEEL_STR(\"[REDACTED]\")".to_string(),
            Ty::Err => format!("({}).public_msg", expr_c),
            Ty::Struct(scn) if self.structs.get(scn).map(|s| s.is_schema).unwrap_or(false) => {
                format!("{}__to_json({})", scn, expr_c)
            }
            _ => "KEEL_STR(\"<value>\")".to_string(),
        }
    }

    fn to_keel_err(&self, expr_c: &str, ty: &Ty) -> String {
        match ty {
            Ty::Err => expr_c.to_string(),
            Ty::Str => format!("keel_err_simple({})", expr_c),
            Ty::Enum(ecn) => {
                if let Some(ei) = self.enums.get(ecn) {
                    // Generate inline switch-like ternary on tag for @http status & @public/@internal messages
                    let mut out = format!("keel_err_simple(KEEL_STR(\"{}\"))", ei.keel_name);
                    for v in ei.variants.iter().rev() {
                        let pub_msg = v
                            .fields
                            .iter()
                            .find(|(_, ft, attrs)| {
                                *ft == Ty::Str && !attrs.iter().any(|a| a.name == "internal")
                            })
                            .map(|(fn_, _, _)| format!("({}).data.v_{}.{}", expr_c, v.name, fn_))
                            .unwrap_or_else(|| format!("KEEL_STR(\"{}\")", v.name));
                        let int_msg = v
                            .fields
                            .iter()
                            .find(|(_, ft, _)| *ft == Ty::Str)
                            .map(|(fn_, _, _)| format!("({}).data.v_{}.{}", expr_c, v.name, fn_))
                            .unwrap_or_else(|| format!("KEEL_STR(\"{}.{}\")", ei.keel_name, v.name));
                        out = format!(
                            "(({}).tag == {} ? keel_err_http({}, KEEL_STR(\"{}\"), {}, {}) : ({}))",
                            expr_c, v.tag, v.http_status, v.name, pub_msg, int_msg, out
                        );
                    }
                    out
                } else {
                    "keel_err_simple(KEEL_STR(\"error\"))".to_string()
                }
            }
            _ => "keel_err_simple(KEEL_STR(\"error\"))".to_string(),
        }
    }

    fn pack_map_val(&mut self, pre: &mut String, vc: &str, vt: &Ty) -> String {
        match vt {
            Ty::Int | Ty::Decimal | Ty::Bool | Ty::Byte | Ty::Unit => format!("(int64_t)({})", vc),
            _ => {
                let ct = self.c_type(vt);
                let bv = format!("__mb_{}", self.next_tmp());
                pre.push_str(&format!(
                    "{} *{} = ({} *)keel_alloc(sizeof({}));\n*{} = {};\n",
                    ct, bv, ct, ct, bv, vc
                ));
                format!("(int64_t)(intptr_t){}", bv)
            }
        }
    }

    fn unpack_map_val(&mut self, raw_var: &str, vt: &Ty) -> String {
        match vt {
            Ty::Int | Ty::Decimal | Ty::Unit => raw_var.to_string(),
            Ty::Bool => format!("({} != 0)", raw_var),
            Ty::Byte => format!("((uint8_t){})", raw_var),
            _ => {
                let ct = self.c_type(vt);
                format!("(*({} *)(intptr_t){})", ct, raw_var)
            }
        }
    }
}

pub fn generate_ts_sdk(prog: &LoadedProgram) -> String {
    let mut ts = String::new();
    ts.push_str("// Auto-generated by Keel (`keel codegen --ts`). Do not edit manually.\n\n");

    let entry = &prog.modules[prog.entry_idx];
    for item in &entry.file.items {
        match item {
            Item::Schema(s) => {
                ts.push_str(&format!("export interface {} {{\n", s.name));
                for f in &s.fields {
                    let ts_ty = type_expr_to_ts(&f.ty);
                    let opt = if f.default.is_some() || matches!(f.ty, TypeExpr::Option(_)) {
                        "?"
                    } else {
                        ""
                    };
                    ts.push_str(&format!("  {}{}: {};\n", f.name, opt, ts_ty));
                }
                ts.push_str("}\n\n");
            }
            Item::Enum(e) => {
                let variants: Vec<String> = e
                    .variants
                    .iter()
                    .map(|v| format!("\"{}\"", v.name))
                    .collect();
                ts.push_str(&format!(
                    "export type {} = {};\n\n",
                    e.name,
                    variants.join(" | ")
                ));
            }
            _ => {}
        }
    }

    ts.push_str(
        r#"export class KeelApiClient {
  constructor(private baseUrl: string, private token?: string) {}

  async request<T>(method: string, path: string, body?: unknown): Promise<T> {
    const headers: Record<string, string> = { "Content-Type": "application/json" };
    if (this.token) headers["Authorization"] = `Bearer ${this.token}`;
    const res = await fetch(`${this.baseUrl}${path}`, {
      method,
      headers,
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    }
    return res.json() as Promise<T>;
  }
}
"#,
    );
    ts
}

fn type_expr_to_ts(t: &TypeExpr) -> String {
    match t {
        TypeExpr::Unit => "void".to_string(),
        TypeExpr::Option(i) => format!("{} | null", type_expr_to_ts(i)),
        TypeExpr::Named(n, args) => match n.as_str() {
            "Int" | "Int64" | "Float" | "Float64" | "Timestamp" | "Duration" => "number".to_string(),
            "Bool" => "boolean".to_string(),
            "String" | "Uuid" | "Decimal" => "string".to_string(),
            "Secret" => "string".to_string(),
            "List" => format!(
                "{}[]",
                args.first().map(type_expr_to_ts).unwrap_or_else(|| "unknown".to_string())
            ),
            "Map" => format!(
                "Record<string, {}>",
                args.last().map(type_expr_to_ts).unwrap_or_else(|| "unknown".to_string())
            ),
            other => other.to_string(),
        },
        _ => "unknown".to_string(),
    }
}

fn sanitize_c_ident(s: &str) -> String {
    match s {
        "int" | "char" | "float" | "double" | "void" | "struct" | "enum" | "union"
        | "switch" | "case" | "default" | "register" | "auto" | "extern" | "static"
        | "const" | "volatile" | "signed" | "unsigned" | "short" | "long" | "sizeof"
        | "typedef" | "goto" | "do" | "inline" | "restrict" => format!("k_{}", s),
        _ => s.to_string(),
    }
}

pub fn escape_c_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out
}
