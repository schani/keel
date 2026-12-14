use crate::ast::*;
use crate::checker::{concurrency_safe, Concurrency, LoadedProgram};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ty {
    Protected(Protection, Box<Ty>),
    Int,
    U16,
    U32,
    U64,
    U128,
    Float,
    Bool,
    Byte,
    Str,
    Bytes,
    Unit,
    Buf,
    Err,
    List(Box<Ty>),
    Map(Box<Ty>, bool),
    Set(bool),
    Option(Box<Ty>),
    Result(Box<Ty>),
    Boxed(Box<Ty>),
    Shared(Box<Ty>),
    Own(Box<Ty>),
    Weak(Box<Ty>),
    Vec(Box<Ty>),
    HeapMap(Box<Ty>, bool),
    HeapSet(Box<Ty>),
    Struct(String),  // C name (e.g. m_main__Order or Order)
    Enum(String),
    Newtype(String), // C name (e.g. m_main__DocId); zero-cost base C type
    Opaque(String),
    Tuple(Vec<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protection { Mutex, RwLock, MutexGuard, RwReadGuard, RwWriteGuard, Frozen }

impl Protection {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Mutex" => Self::Mutex, "RwLock" => Self::RwLock, "Frozen" => Self::Frozen,
            "MutexGuard" => Self::MutexGuard, "RwReadGuard" => Self::RwReadGuard, "RwWriteGuard" => Self::RwWriteGuard,
            _ => return None,
        })
    }
    fn guard(self) -> bool { matches!(self, Self::MutexGuard | Self::RwReadGuard | Self::RwWriteGuard) }
    fn projects(self) -> bool { self.guard() || self == Self::Frozen }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeKind {
    Struct,
    Enum,
    Newtype,
    Opaque,
}

#[derive(Debug, Clone)]
struct StructInfo {
    c_name: String,
    keel_name: String,
    is_packed: bool,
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
    is_unsafe: bool,
}

#[derive(Debug, Clone)]
struct CapInfo {
    id: i32,
    ty: Ty,
    display_name: String,
}

#[derive(Debug, Clone)]
struct LocalVar {
    c_name: String,
    ty: Ty,
    is_mut: bool,
    is_ptr: bool, // e.g. mut self passed by pointer
    drop_skip_var: String,
}

#[derive(Debug, Clone)]
struct CleanupScope {
    cleanups: Vec<String>,
    is_loop: bool,
}

pub struct Codegen<'a> {
    prog: &'a LoadedProgram,
    test_mode: bool,

    // Global resolved tables
    structs: HashMap<String, StructInfo>,       // c_name -> info
    enums: HashMap<String, EnumInfo>,           // c_name -> info
    newtypes: HashMap<String, Ty>,              // c_name -> base_ty
    fns: HashMap<String, FnSig>,                // c_name -> sig
    generic_fns: HashMap<String, (usize, FnDecl)>, // c_name -> (mod_idx, FnDecl)
    monomorphized: HashSet<String>,             // specialized C names already emitted
    methods: HashMap<(String, String), FnSig>,  // (type_c_name, method_name) -> sig
    caps: HashMap<String, CapInfo>,             // fq_key -> CapInfo

    // Per-module name resolution: (mod_idx, name) -> c_name
    type_lookup: HashMap<(usize, String), (String, TypeKind)>,
    fn_lookup: HashMap<(usize, String), String>,
    mod_alias_lookup: HashMap<(usize, String), usize>, // (mod_idx, alias/short) -> target_mod_idx
    const_lookup: HashMap<(usize, String), (String, Ty)>,
    cap_lookup: HashMap<(usize, String), String>,      // (mod_idx, cap_name) -> fq_key

    // Collected generic wrapper typedefs to emit in header
    needed_tuples: Vec<(String, Vec<Ty>)>,
    emitted_tuples: HashSet<String>,
    needed_opts: BTreeMap<String, Ty>,
    needed_results: BTreeMap<String, Ty>,
    needed_helpers: HashSet<String>,

    // Lifted top-level C definitions (closures, generic instantiations, sort helpers)
    lifted_decls: String,
    lifted_defs: String,

    // Current function state
    cur_mod: usize,
    cur_fn_ret: Ty,
    cur_fn_fallible: bool,
    unsafe_context: bool,
    heap_receiver: bool,
    inout_persist: HashMap<String, String>,
    inout_place: bool,
    type_env: HashMap<String, Ty>,
    scopes: Vec<HashMap<String, LocalVar>>,
    moved: HashSet<String>,
    readonly_params: HashSet<(String, String)>,
    readonly_bindings: HashSet<String>,
    cleanup_slots: HashMap<String, String>,
    type_error: std::cell::RefCell<Option<String>>,
    worker_callbacks: HashSet<String>,
    owned_projections: HashSet<usize>,
    packed_field_exprs: HashSet<usize>,
    unaddressable_index_exprs: HashSet<usize>,
    string_loans: HashMap<String, HashSet<String>>,
    string_loan_exprs: HashMap<usize, HashSet<String>>,
    cleanup_scopes: Vec<CleanupScope>,
    tmp_counter: usize,
    needs_stack_probe: bool,
    out: String,
}

pub fn generate_c(prog: &LoadedProgram, test_mode: bool) -> Result<String, String> {
    let mut readonly = HashSet::new();
    loop {
        let count = readonly.len();
        let (output, params) = generate_checked_pass(prog, test_mode, readonly)?;
        if params.len() == count { return Ok(output); }
        readonly = params;
    }
}

fn generate_checked_pass(prog: &LoadedProgram, test_mode: bool, readonly: HashSet<(String, String)>)
    -> Result<(String, HashSet<(String, String)>), String> {
    let mut cg = Codegen {
        prog,
        test_mode,
        structs: HashMap::new(),
        enums: HashMap::new(),
        newtypes: HashMap::new(),
        fns: HashMap::new(),
        generic_fns: HashMap::new(),
        monomorphized: HashSet::new(),
        methods: HashMap::new(),
        caps: HashMap::new(),
        type_lookup: HashMap::new(),
        fn_lookup: HashMap::new(),
        mod_alias_lookup: HashMap::new(),
        const_lookup: HashMap::new(),
        cap_lookup: HashMap::new(),
        needed_tuples: Vec::new(),
        emitted_tuples: HashSet::new(),
        needed_opts: BTreeMap::new(),
        needed_results: BTreeMap::new(),
        needed_helpers: HashSet::new(),
        lifted_decls: String::new(),
        lifted_defs: String::new(),
        cur_mod: 0,
        cur_fn_ret: Ty::Unit,
        cur_fn_fallible: false,
        unsafe_context: false,
        heap_receiver: false,
        inout_persist: HashMap::new(),
        inout_place: false,
        type_env: HashMap::new(),
        scopes: Vec::new(),
        moved: HashSet::new(),
        readonly_params: readonly,
        readonly_bindings: HashSet::new(),
        cleanup_slots: HashMap::new(),
        type_error: Default::default(),
        worker_callbacks: HashSet::new(),
        owned_projections: HashSet::new(),
        packed_field_exprs: HashSet::new(),
        unaddressable_index_exprs: HashSet::new(),
        string_loans: HashMap::new(),
        string_loan_exprs: HashMap::new(),
        cleanup_scopes: Vec::new(),
        tmp_counter: 0,
        needs_stack_probe: false,
        out: String::new(),
    };
    cg.collect_symbols()?;
    cg.check_wrapper_declarations()?;
    let output = cg.emit_program()?;
    if let Some(error) = cg.type_error.into_inner() { return Err(error); }
    Ok((output, cg.readonly_params))
}

impl<'a> Codegen<'a> {
    fn concurrency_safe(&self, ty: &Ty, property: Concurrency) -> bool {
        concurrency_safe(ty, property, &|nominal| match nominal {
            Ty::Struct(n) => self.structs[n].fields.iter().map(|f| f.1.clone()).collect(),
            Ty::Enum(n) => self.enums[n].variants.iter().flat_map(|v| &v.fields).map(|f| f.1.clone()).collect(),
            Ty::Newtype(n) => vec![self.newtype_base(n)],
            _ => unreachable!(),
        })
    }

    fn check_wrapper(&self, ty: &Ty) -> Result<(), String> {
        let (inner, property) = match ty {
            Ty::Shared(t) | Ty::Weak(t) => (t, Concurrency::Syncable),
            Ty::Protected(Protection::Mutex | Protection::RwLock, t) => (t, Concurrency::Sendable),
            Ty::Protected(Protection::Frozen, t) => (t, Concurrency::Freezable),
            Ty::Option(t) | Ty::Result(t) | Ty::Own(t) | Ty::Vec(t) | Ty::HeapMap(t, _) |
            Ty::HeapSet(t) | Ty::List(t) | Ty::Map(t, _) | Ty::Boxed(t) |
            Ty::Protected(_, t) => return self.check_wrapper(t),
            Ty::Fn(params, ret) => {
                for p in params { self.check_wrapper(p)?; }
                return self.check_wrapper(ret);
            }
            Ty::Tuple(ts) => return ts.iter().try_for_each(|t| self.check_wrapper(t)),
            _ => return Ok(()),
        };
        if !self.concurrency_safe(inner, property) {
            return Err(format!("{:?} requires a {:?} payload", ty, property));
        }
        self.check_wrapper(inner)
    }

    fn check_wrapper_declarations(&self) -> Result<(), String> {
        for s in self.structs.values() {
            for f in &s.fields { self.check_wrapper(&f.1)?; }
        }
        for e in self.enums.values() {
            for v in &e.variants {
                for f in &v.fields { self.check_wrapper(&f.1)?; }
            }
        }
        for sig in self.fns.values().chain(self.methods.values()) {
            for (_, ty, _, _) in &sig.params { self.check_wrapper(ty)?; }
            self.check_wrapper(&sig.ret)?;
        }
        for ty in self.newtypes.values() { self.check_wrapper(ty)?; }
        Ok(())
    }

    fn next_tmp(&mut self) -> usize {
        self.tmp_counter += 1;
        self.tmp_counter
    }

    fn newtype_base(&self, cn: &str) -> Ty {
        let mut cur = self.newtypes.get(cn).cloned().unwrap_or(Ty::Int);
        let mut depth = 0;
        while let Ty::Newtype(inner) = cur {
            if depth > 16 {
                return Ty::Int;
            }
            cur = self.newtypes.get(&inner).cloned().unwrap_or(Ty::Int);
            depth += 1;
        }
        cur
    }

    fn ty_mentions_user_type(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Struct(_) | Ty::Enum(_) => true,
            Ty::Newtype(cn) => {
                let b = self.newtype_base(cn);
                self.ty_mentions_user_type(&b)
            }
            Ty::Option(i) | Ty::Result(i) => self.ty_mentions_user_type(i),
            Ty::Tuple(es) => es.iter().any(|e| self.ty_mentions_user_type(e)),
            _ => false,
        }
    }

    fn ty_mentions_tuple(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Tuple(_) => true,
            Ty::Newtype(cn) => {
                let b = self.newtype_base(cn);
                self.ty_mentions_tuple(&b)
            }
            Ty::Option(i) | Ty::Result(i) => self.ty_mentions_tuple(i),
            _ => false,
        }
    }

    fn has_niche(ty: &Ty) -> bool {
        matches!(ty, Ty::Own(_) | Ty::Shared(_) | Ty::Weak(_) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) | Ty::Protected(..))
    }

    fn option_test(value: &str, inner: &Ty) -> String {
        if Self::has_niche(inner) { format!("(({}) != 0)", value) }
        else { format!("({}).is_some", value) }
    }

    fn option_value(value: &str, inner: &Ty) -> String {
        if Self::has_niche(inner) { value.to_string() }
        else { format!("({}).val", value) }
    }

    fn option_some(&mut self, value: &str, inner: &Ty) -> String {
        if Self::has_niche(inner) { value.to_string() }
        else {
            let ct = self.c_type(&Ty::Option(Box::new(inner.clone())));
            format!("(({}){{ .is_some = true, .val = ({}) }})", ct, value)
        }
    }

    fn option_none(&mut self, opt: &Ty) -> String {
        let ct = self.c_type(opt);
        if matches!(opt, Ty::Option(inner) if Self::has_niche(inner)) { format!("(({})0)", ct) }
        else { format!("(({}){{ .is_some = false }})", ct) }
    }

    fn c_type(&mut self, ty: &Ty) -> String {
        match ty {
            Ty::Int | Ty::Unit | Ty::Opaque(_) => "int64_t".to_string(),
            Ty::U16 => "uint16_t".to_string(),
            Ty::U32 => "uint32_t".to_string(),
            Ty::U64 => "uint64_t".to_string(),
            Ty::U128 => "KeelU128".to_string(),
            Ty::Float => "double".to_string(),
            Ty::Bool => "bool".to_string(),
            Ty::Byte => "uint8_t".to_string(),
            Ty::Str | Ty::Bytes => "KeelStr".to_string(),
            Ty::Buf => "KeelBuf*".to_string(),
            Ty::Err => "KeelErr".to_string(),
            Ty::List(_) => "KeelList".to_string(),
            Ty::Map(_, int) | Ty::Set(int) => if *int { "KeelIntMap" } else { "KeelMap" }.into(),
            Ty::Option(inner) if Self::has_niche(inner) => self.c_type(inner),
            Ty::Option(inner) => {
                let _ = self.c_type(inner);
                let m = self.mangle_ty(inner);
                let name = format!("KeelOpt_{}", m);
                self.needed_opts.entry(name.clone()).or_insert_with(|| (**inner).clone());
                name
            }
            Ty::Result(inner) => {
                let _ = self.c_type(inner);
                let m = self.mangle_ty(inner);
                let name = format!("KeelRes_{}", m);
                self.needed_results.entry(name.clone()).or_insert_with(|| (**inner).clone());
                name
            }
            Ty::Protected(Protection::Frozen, inner) | Ty::Boxed(inner) => format!("{}*", self.c_type(inner)),
            Ty::Protected(..) => "KeelProtect *".into(),
            Ty::Shared(inner) | Ty::Own(inner) | Ty::Weak(inner) => format!("{}*", self.c_type(inner)),
            Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) => "int64_t".to_string(),
            Ty::Struct(c) | Ty::Enum(c) => c.clone(),
            Ty::Newtype(c) => {
                let base = self.newtype_base(c);
                self.c_type(&base)
            }
            Ty::Tuple(elems) => {
                for e in elems {
                    let _ = self.c_type(e);
                }
                let m = self.mangle_ty(ty);
                let name = format!("Keel{}", m);
                if self.emitted_tuples.insert(name.clone()) {
                    self.needed_tuples.push((name.clone(), elems.clone()));
                }
                name
            }
            Ty::Fn(_, _) => "KeelClosure".to_string(),
            Ty::Unknown => "int64_t".to_string(),
        }
    }

    fn mangle_ty(&self, ty: &Ty) -> String {
        match ty {
            Ty::Int => "Int".to_string(),
            Ty::U16 => "U16".to_string(),
            Ty::U32 => "U32".to_string(),
            Ty::U64 => "U64".to_string(),
            Ty::U128 => "U128".to_string(),
            Ty::Float => "Float".to_string(),
            Ty::Bool => "Bool".to_string(),
            Ty::Byte => "Byte".to_string(),
            Ty::Str => "Str".to_string(),
            Ty::Bytes => "Bytes".to_string(),
            Ty::Unit => "Unit".to_string(),
            Ty::Buf => "Buf".to_string(),
            Ty::Err => "Err".to_string(),
            Ty::List(inner) => format!("List_{}", self.mangle_ty(inner)),
            Ty::Map(inner, int) => format!("Map_{}_{}", Self::map_key_name(*int), self.mangle_ty(inner)),
            Ty::Set(int) => format!("Set_{}", Self::map_key_name(*int)),
            Ty::Option(inner) => format!("Opt_{}", self.mangle_ty(inner)),
            Ty::Result(inner) => format!("Res_{}", self.mangle_ty(inner)),
            Ty::Protected(kind, inner) => format!("{:?}_{}", kind, self.mangle_ty(inner)),
            Ty::Boxed(inner) => format!("Box_{}", self.mangle_ty(inner)),
            Ty::Shared(inner) => format!("Shared_{}", self.mangle_ty(inner)),
            Ty::Own(inner) => format!("Own_{}", self.mangle_ty(inner)),
            Ty::Weak(inner) => format!("Weak_{}", self.mangle_ty(inner)),
            Ty::Vec(inner) => format!("Vec_{}", self.mangle_ty(inner)),
            Ty::HeapMap(inner, int) => format!("HeapMap_{}_{}", if *int { "Int" } else { "Str" }, self.mangle_ty(inner)),
            Ty::HeapSet(inner) => format!("HeapSet_{}", self.mangle_ty(inner)),
            Ty::Struct(c) | Ty::Enum(c) | Ty::Newtype(c) | Ty::Opaque(c) => c.clone(),
            Ty::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(|e| self.mangle_ty(e)).collect();
                format!("Tup_{}_{}", elems.len(), parts.join("_"))
            }
            Ty::Fn(ps, r) => {
                let parts: Vec<String> = ps.iter().map(|p| self.mangle_ty(p)).collect();
                format!("Fn_{}_{}", parts.join("_"), self.mangle_ty(r))
            }
            Ty::Unknown => "Any".to_string(),
        }
    }

    fn is_packed_pod_ty(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Int | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 => true,
            Ty::Struct(cn) => self.structs.get(cn).is_some_and(|s| s.is_packed),
            _ => false,
        }
    }

    fn is_unit_enum(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Enum(cn) => self.enums.get(cn).is_some_and(|e| e.variants.iter().all(|v| v.fields.is_empty())),
            _ => false,
        }
    }

    fn emit_packed_static_call(
        &mut self,
        tcn: &str,
        field: &str,
        args: &[CallArg],
    ) -> Result<Option<(String, String, Ty)>, String> {
        let is_packed = self.structs.get(tcn).is_some_and(|s| s.is_packed);
        if !is_packed { return Ok(None); }
        match field {
            "size_bytes" => {
                if !args.is_empty() { return Err("size_bytes expects 0 arguments".into()); }
                Ok(Some((String::new(), format!("((int64_t)sizeof({}))", tcn), Ty::Int)))
            }
            "from_slab" => {
                if args.len() != 2 { return Err("from_slab expects 2 arguments (slab, offset)".into()); }
                let (p0, c0, _) = self.emit_expr(&args[0].value, None)?;
                let (p1, c1, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                Ok(Some((format!("{}{}", p0, p1), format!("__keel_from_slab_{}(({}).handle, {})", tcn, c0, c1), Ty::Struct(tcn.to_string()))))
            }
            "from_bytes" => {
                if args.len() != 2 { return Err("from_bytes expects 2 arguments (bytes, offset)".into()); }
                let (p0, c0, _) = self.emit_expr(&args[0].value, None)?;
                let (p1, c1, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                Ok(Some((format!("{}{}", p0, p1), format!("__keel_from_bytes_{}({}, {})", tcn, c0, c1), Ty::Struct(tcn.to_string()))))
            }
            _ => Ok(None),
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
            Ty::Option(inner) if Self::has_niche(inner) => self.pack_shared_i64(expr_c, inner),
            Ty::Int | Ty::Unit | Ty::Opaque(_) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) => expr_c.to_string(),
            Ty::Bool | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64 => format!("((int64_t)({}))", expr_c),
            Ty::Float => format!("keel_float_to_bits({})", expr_c),
            Ty::Newtype(cn) => {
                let base = self.newtype_base(cn);
                self.pack_shared_i64(expr_c, &base)
            }
            Ty::Protected(..) | Ty::Shared(_) | Ty::Own(_) | Ty::Weak(_) | Ty::Boxed(_) => format!("((int64_t)(intptr_t)({}))", expr_c),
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
            Ty::Option(inner) if Self::has_niche(inner) => self.unpack_shared_i64(expr_c, inner),
            Ty::Int | Ty::Unit | Ty::Opaque(_) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) => expr_c.to_string(),
            Ty::Bool => format!("(({}) != 0)", expr_c),
            Ty::Byte => format!("((uint8_t)({}))", expr_c),
            Ty::U16 => format!("((uint16_t)({}))", expr_c),
            Ty::U32 => format!("((uint32_t)({}))", expr_c),
            Ty::U64 => format!("((uint64_t)({}))", expr_c),
            Ty::Float => format!("keel_bits_to_float({})", expr_c),
            Ty::Newtype(cn) => {
                let base = self.newtype_base(cn);
                self.unpack_shared_i64(expr_c, &base)
            }
            Ty::Protected(..) => format!("(({})(intptr_t)({}))", self.c_type(ty), expr_c),
            Ty::Shared(inner) | Ty::Own(inner) | Ty::Weak(inner) | Ty::Boxed(inner) => {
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

    fn track_list(&mut self, list: String, ty: &Ty) -> String {
        if !self.has_ownership(ty) { return list; }
        let retain = self.ownership_hook(ty, "retain");
        let release = self.ownership_hook(ty, "drop");
        format!("keel_list_track_elements({}, {}, {})", list, retain, release)
    }

    fn heap_set_managed_key(ty: &Ty) -> bool {
        Self::has_niche(ty) || matches!(ty, Ty::Option(inner) if Self::has_niche(inner))
    }

    fn heap_set_key_kind(ty: &Ty) -> Result<&'static str, String> {
        match ty {
            Ty::Str => Ok("strmap"),
            Ty::Int => Ok("hintmap"),
            _ if Self::heap_set_managed_key(ty) => Ok("hintmap"),
            _ => Err(format!("invalid HeapSet element type {:?}", ty)),
        }
    }

    fn map_key_type(int: bool) -> Ty { if int { Ty::Int } else { Ty::Str } }

    fn map_key_name(int: bool) -> &'static str { if int { "Int" } else { "Str" } }

    fn map_prefix(int: bool) -> &'static str { if int { "keel_intmap_" } else { "keel_map_" } }

    fn heap_element_boxed(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Struct(cn) => self.single_int_field(cn).is_none(),
            Ty::Tuple(_) | Ty::Enum(_) | Ty::U128 | Ty::List(_) | Ty::Map(..) | Ty::Set(_) | Ty::Result(_) => true,
            Ty::Option(inner) => !Self::has_niche(inner),
            _ => false,
        }
    }

    fn heap_element_pack(&mut self, pre: &mut String, value: &str, ty: &Ty) -> String {
        if !self.heap_element_boxed(ty) { return self.pack_shared_i64(value, ty); }
        let ct = self.c_type(ty);
        let tmp = format!("__elem_{}", self.next_tmp());
        let persist = self.ownership_code(&format!("(*{})", tmp), ty, "persist");
        pre.push_str(&format!("{} *{} = malloc(sizeof({}));\nif (!{}) abort();\n*{} = {};\n{}", ct, tmp, ct, tmp, tmp, value, persist));
        format!("((int64_t)(intptr_t){})", tmp)
    }

    fn heap_element_unpack(&mut self, value: &str, ty: &Ty) -> String {
        if !self.heap_element_boxed(ty) { return self.unpack_shared_i64(value, ty); }
        let ct = self.c_type(ty);
        format!("(*({} *)(intptr_t)({}))", ct, value)
    }

    fn heap_element_track(&mut self, handle: &str, kind: &str, ty: &Ty) -> String {
        let boxed = self.heap_element_boxed(ty);
        if !boxed && !self.has_ownership(ty) { return handle.to_string(); }
        let hook = format!("__keel_heap_elem_drop_{}", self.mangle_ty(ty));
        if self.needed_helpers.insert(hook.clone()) {
            self.lifted_decls.push_str(&format!("static void {}(int64_t);\n", hook));
            let value = self.heap_element_unpack("raw", ty);
            let drop = self.ownership_code(&value, ty, if boxed { "heap_drop" } else { "drop" });
            let body = if boxed { format!("if (!raw) return;\n{}free((void *)(intptr_t)raw);\n", drop) } else { drop };
            self.lifted_defs.push_str(&format!("static void {}(int64_t raw) {{\n{}}}\n", hook, body));
        }
        format!("keel_{}_track({}, {})", kind, handle, hook)
    }

    fn has_heap_receiver(sig: &FnSig) -> bool {
        matches!(sig.params.first(), Some((name, _, mutable, inout)) if name == "self" && (*mutable || *inout))
    }

    fn inout_persists(param: &(String, Ty, bool, bool)) -> bool {
        param.3 && param.0 != "self" && matches!(param.1, Ty::Str | Ty::Bytes)
    }

    fn persisted_place(&self, expr: &Expr) -> String {
        match expr {
            Expr::Ident(name, _) => {
                if let Some(var) = self.lookup_var(name) {
                    if let Some(flag) = self.inout_persist.get(&var.c_name) { return flag.clone(); }
                    if name == "self" && self.heap_receiver { return "__heap_self".into(); }
                }
                "false".into()
            }
            Expr::Field { obj, .. } | Expr::Index { obj, .. } => {
                if self.heap_place(expr) || matches!(self.place_type(obj), Ty::Protected(k, _) if k.guard()) { "true".into() }
                else { self.persisted_place(obj) }
            }
            Expr::Inout { expr, .. } => self.persisted_place(expr),
            _ if self.heap_place(expr) => "true".into(),
            _ => "false".into(),
        }
    }

    fn guard_place(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Field { obj, .. } | Expr::Index { obj, .. } =>
                matches!(self.place_type(obj), Ty::Protected(Protection::MutexGuard | Protection::RwWriteGuard, _)) || self.guard_place(obj),
            _ => false,
        }
    }

    fn drop_call(sig: &FnSig, value: &str, heap: bool) -> String {
        if Self::has_heap_receiver(sig) { format!("{}(&({}), {});\n", sig.c_name, value, heap) }
        else { format!("{}({});\n", sig.c_name, value) }
    }

    fn ownership_code(&mut self, value: &str, ty: &Ty, op: &str) -> String {
        let retain = op == "retain";
        let persist = op == "persist";
        let mut out = String::new();
        let f = match ty {
            Ty::Protected(kind, _) if !persist && kind.guard() => { if retain { return out; } "keel_protect_unlock" }
            Ty::Protected(..) | Ty::Shared(_) if !persist => if retain { "keel_shared_retain" } else { "keel_shared_release" },
            Ty::Fn(_, _) if !persist => if retain { "keel_closure_retain" } else { "keel_closure_release" },
            Ty::Weak(_) if !persist => if retain { "keel_weak_retain" } else { "keel_weak_release" },
            Ty::Own(inner) if !retain && !persist => {
                let hook = self.ownership_hook(inner, "heap_drop");
                return format!("keel_own_dispose({value}, {hook});\n");
            }
            Ty::Str | Ty::Bytes if persist => return format!("{0} = keel_str_persist({0});\n", value),
            Ty::Str | Ty::Bytes if matches!(op, "heap_drop" | "capture_drop") => "keel_str_free_persist",
            Ty::Vec(inner) if !retain && !persist => {
                if matches!(inner.as_ref(), Ty::Str | Ty::Bytes) { "keel_strvec_free" } else { "keel_intvec_free" }
            }
            Ty::HeapMap(inner, int) if !retain && !persist => match (*int, matches!(inner.as_ref(), Ty::Str | Ty::Bytes)) {
                (false, false) => "keel_strmap_free", (false, true) => "keel_strmap_free_str",
                (true, false) => "keel_hintmap_free", (true, true) => "keel_hintmap_free_str",
            },
            Ty::HeapSet(inner) if !retain && !persist => if **inner == Ty::Str { "keel_strmap_free" } else { "keel_hintmap_free" },
            Ty::List(_) if !persist => {
                if retain { "keel_list_clone_shallow" } else { "keel_list_release" }
            }
            Ty::Map(_, int) | Ty::Set(int) if !persist => match (*int, retain) {
                (false, true) => "keel_map_clone_shallow", (false, false) => "keel_map_release",
                (true, true) => "keel_intmap_clone_shallow", (true, false) => "keel_intmap_release",
            },
            Ty::Option(inner) => {
                let code = self.ownership_code(&Self::option_value(value, inner), inner, op);
                return if code.is_empty() { code } else {
                    format!("if ({}) {{\n{}}}\n", Self::option_test(value, inner), code)
                };
            }
            Ty::Err if matches!(op, "persist" | "heap_drop" | "capture_drop") => {
                return ["code", "public_msg", "internal_msg"].iter().map(|f|
                    self.ownership_code(&format!("({}).{}", value, f), &Ty::Str, op)).collect();
            }
            Ty::Result(inner) => {
                let err = self.ownership_code(&format!("({}).err", value), &Ty::Err, op);
                let code = self.ownership_code(&format!("({}).ok", value), inner, op);
                if !err.is_empty() {
                    return format!("if (({}).is_ok) {{\n{}}} else {{\n{}}}\n", value, code, err);
                }
                return if code.is_empty() { code } else { format!("if (({}).is_ok) {{\n{}}}\n", value, code) };
            }
            Ty::Tuple(ts) => {
                for (i, t) in ts.iter().enumerate().rev() {
                    out.push_str(&self.ownership_code(&format!("({}).f{}", value, i), t, op));
                }
                return out;
            }
            Ty::Struct(cn) => {
                if op == "heap_drop" || op == "drop" {
                    if let Some(sig) = self.methods.get(&(cn.clone(), "drop".to_string())).cloned() {
                        let wrapper = format!("__keel_user_drop_{cn}");
                        if self.needed_helpers.insert(wrapper.clone()) {
                            let args = if Self::has_heap_receiver(&sig) { "v, persistent".to_string() } else { format!("*({cn} *)v") };
                            self.lifted_decls.push_str(&format!("static void {wrapper}(void *, bool);\n"));
                            self.lifted_defs.push_str(&format!("static void {wrapper}(void *v, bool persistent) {{ {}({args}); }}\n", sig.c_name));
                        }
                        out.push_str(&format!("keel_user_drop({wrapper}, &({value}), {});\n", op == "heap_drop"));
                    }
                }
                if let Some(si) = self.structs.get(cn).cloned() {
                    for (field, t, _, _) in si.fields.iter().rev() {
                        out.push_str(&self.ownership_code(&format!("({}).{}", value, sanitize_c_ident(field)), t, op));
                    }
                }
                return out;
            }
            Ty::Enum(cn) => {
                if let Some(ei) = self.enums.get(cn).cloned() {
                    for v in &ei.variants {
                        let mut body = String::new();
                        for (field, t, _) in v.fields.iter().rev() {
                            body.push_str(&self.ownership_code(&format!("({}).data.v_{}.{}", value, v.name, field), t, op));
                        }
                        if !body.is_empty() {
                            out.push_str(&format!("if (({}).tag == {}) {{\n{}}}\n", value, v.tag, body));
                        }
                    }
                }
                return out;
            }
            _ => return out,
        };
        format!("{}({});\n", f, value)
    }

    fn protected_pointer(&mut self, kind: Protection, inner: &Ty, value: &str) -> String {
        if kind == Protection::Frozen { value.to_string() }
        else { format!("(({} *)keel_protect_value({}))", self.c_type(inner), value) }
    }

    fn project_protected(&mut self, pre: String, value: String, ty: Ty) -> (String, String, Ty) {
        if let Ty::Protected(kind, inner) = &ty {
            if kind.projects() {
                let ptr = self.protected_pointer(*kind, inner, &value);
                return (pre, format!("(*({}))", ptr), (**inner).clone());
            }
        }
        (pre, value, ty)
    }

    fn stage_protected(&mut self, expr: &Expr, mut pre: String, value: String, ty: &Ty) -> (String, String, String) {
        if !matches!(ty, Ty::Protected(k, _) if k.projects()) || self.expr_is_borrow(expr) {
            return (pre, value, String::new());
        }
        let tmp = format!("__view_owner_{}", self.next_tmp());
        let ct = self.c_type(ty);
        pre.push_str(&format!("{} {} = {};\n", ct, tmp, value));
        self.begin_call();
        let (binding, _) = self.bind_local(&tmp, ty, &mut pre);
        let cleanup = self.cleanup_scopes.pop().unwrap().cleanups.concat();
        (pre, binding, cleanup)
    }

    fn finish_protected(&mut self, result: (String, String, Ty), cleanup: &str, copy: bool) -> Result<(String, String, Ty), String> {
        let (mut pre, value, ty) = result;
        if copy && self.ownership_kinds(&ty).1 {
            return Err("cannot copy an affine protected payload".into());
        }
        let tmp = format!("__view_result_{}", self.next_tmp());
        let walk = if copy { self.snapshot_code(&tmp, &ty, "thaw") } else { String::new() };
        if cleanup.is_empty() && walk.is_empty() { return Ok((pre, value, ty)); }
        if ty == Ty::Unit {
            if value != "0" { pre.push_str(&format!("(void)({});\n", value)); }
            pre.push_str(cleanup);
            return Ok((pre, "0".into(), ty));
        }
        let ct = self.c_type(&ty);
        pre.push_str(&format!("{} {} = {};\n", ct, tmp, value));
        pre.push_str(&walk);
        pre.push_str(cleanup);
        Ok((pre, tmp, ty))
    }

    fn protected_origin(&self, expr: &Expr) -> bool {
        if matches!(self.place_type(expr), Ty::Protected(k, _) if k.projects()) { return true; }
        match expr {
            Expr::Field { obj, .. } | Expr::Index { obj, .. } => self.protected_origin(obj),
            _ => false,
        }
    }

    fn snapshot_code(&mut self, value: &str, ty: &Ty, mode: &str) -> String {
        let drop = mode == "snapshot_drop";
        let freeze = mode == "freeze";
        match ty {
            Ty::Own(inner) => {
                let ct = self.c_type(inner);
                if drop {
                    let hook = self.ownership_hook(inner, "snapshot_drop");
                    format!("if ({0}) {{ {1}({0}); free({0}); }}\n", value, hook)
                } else {
                    let tmp = format!("__snapshot_own_{}", self.next_tmp());
                    let hook = self.ownership_hook(inner, "snapshot_freeze");
                    format!("if ({0}) {{ {1} *{2} = keel_snapshot_alloc(sizeof({1}), true); *{2} = *({0}); {3}({2}); {0} = {2}; }}\n", value, ct, tmp, hook)
                }
            },
            Ty::Str | Ty::Bytes => if drop { format!("keel_str_free_persist({});\n", value) }
                else { format!("{0} = keel_str_{1}({0});\n", value, if freeze { "persist" } else { "copy" }) },
            Ty::List(inner) => {
                let i = format!("__i_{}", self.next_tmp());
                let ct = self.c_type(inner);
                let elem = format!("(({} *)({}).hdr->data)[{}]", ct, value, i);
                let walk = self.snapshot_code(&elem, inner, mode);
                let init = if drop { String::new() } else { format!("{0} = keel_snapshot_list({0}, {1});\n", value, freeze) };
                let fini = if drop { format!("free(({0}).hdr->data); free(({0}).hdr);\n", value) } else { String::new() };
                let walk = if walk.is_empty() { walk } else { format!("for (int64_t {0} = 0; {0} < ({1}).hdr->len; ++{0}) {{\n{2}}}\n", i, value, walk) };
                format!("{0}if (({1}).hdr) {{\n{2}{3}}}\n", init, value, walk, fini)
            },
            Ty::Map(..) | Ty::Set(_) => {
                let (inner, int) = match ty {
                    Ty::Map(inner, int) => (inner.as_ref(), *int),
                    Ty::Set(int) => (&Ty::Int, *int),
                    _ => unreachable!(),
                };
                let i = format!("__i_{}", self.next_tmp());
                let ent = format!("({}).hdr->entries[{}]", value, i);
                let raw = format!("{}.val", ent);
                let key = if int { String::new() } else { self.snapshot_code(&format!("{}.key", ent), &Ty::Str, mode) };
                let raw_copy = if matches!(inner, Ty::Int | Ty::U16 | Ty::U32 | Ty::U64 | Ty::Unit | Ty::Bool | Ty::Byte) { String::new() }
                    else if drop {
                        let unpacked = self.unpack_map_val(&raw, inner);
                        format!("{}free((void *)(intptr_t){});\n", self.snapshot_code(&unpacked, inner, mode), raw)
                    } else {
                        let ct = self.c_type(inner);
                        let tmp = format!("__map_snapshot_{}", self.next_tmp());
                        let unpacked = self.unpack_map_val(&raw, inner);
                        let fixup = self.snapshot_code(&format!("(*{})", tmp), inner, mode);
                        if freeze {
                            format!("{} *{} = keel_snapshot_alloc(sizeof({}), true);\n*{} = {};\n{}{} = (int64_t)(intptr_t){};\n", ct, tmp, ct, tmp, unpacked, fixup, raw, tmp)
                        } else {
                            let alloc = if self.has_ownership(inner) { format!("keel_map_value_alloc(sizeof({}), {})", ct, self.ownership_hook(inner, "drop")) } else { format!("keel_alloc(sizeof({}))", ct) };
                            format!("{} *{} = {};\n*{} = {};\n{}{} = (int64_t)(intptr_t){};\n", ct, tmp, alloc, tmp, unpacked, fixup, raw, tmp)
                        }
                    };
                let snapshot = if int { "keel_snapshot_intmap" } else { "keel_snapshot_map" };
                let init = if drop { String::new() } else { format!("{0} = {1}({0}, {2});\n", value, snapshot, freeze) };
                let fini = if drop { format!("free(({0}).hdr->entries); free(({0}).hdr);\n", value) } else { String::new() };
                format!("{0}if (({1}).hdr) {{\nfor (int64_t {2} = 0; {2} < ({1}).hdr->cap; ++{2}) {{ if ({3}.state == 1) {{\n{4}{5}}} }}\n{6}}}\n", init, value, i, ent, key, raw_copy, fini)
            },
            Ty::Option(inner) => {
                let walk = self.snapshot_code(&Self::option_value(value, inner), inner, mode);
                if walk.is_empty() { walk } else { format!("if ({}) {{\n{}}}\n", Self::option_test(value, inner), walk) }
            },
            Ty::Result(inner) => {
                let ok = self.snapshot_code(&format!("({}).ok", value), inner, mode);
                let err = self.snapshot_code(&format!("({}).err", value), &Ty::Err, mode);
                format!("if (({}).is_ok) {{\n{}}} else {{\n{}}}\n", value, ok, err)
            },
            Ty::Err => ["code", "public_msg", "internal_msg"].iter().map(|f| self.snapshot_code(&format!("({}).{}", value, f), &Ty::Str, mode)).collect(),
            Ty::Tuple(fields) => fields.iter().enumerate().map(|(i, t)| self.snapshot_code(&format!("({}).f{}", value, i), t, mode)).collect(),
            Ty::Struct(cn) => self.structs.get(cn).cloned().map(|s| s.fields.iter().map(|(f, t, _, _)| self.snapshot_code(&format!("({}).{}", value, sanitize_c_ident(f)), t, mode)).collect()).unwrap_or_default(),
            Ty::Enum(cn) => self.enums.get(cn).cloned().map(|e| e.variants.iter().map(|v| {
                let body: String = v.fields.iter().map(|(f, t, _)| self.snapshot_code(&format!("({}).data.v_{}.{}", value, v.name, f), t, mode)).collect();
                if body.is_empty() { body } else { format!("if (({}).tag == {}) {{\n{}}}\n", value, v.tag, body) }
            }).collect()).unwrap_or_default(),
            Ty::Newtype(cn) => self.snapshot_code(value, &self.newtype_base(cn), mode),
            _ if !self.ownership_kinds(ty).1 => self.ownership_code(value, ty, if drop { "drop" } else { "retain" }),
            _ => String::new(),
        }
    }

    fn ownership_hook(&mut self, ty: &Ty, op: &str) -> String {
        let hook = format!("__keel_{}_{}", op, self.mangle_ty(ty));
        if self.needed_helpers.insert(hook.clone()) {
            self.lifted_decls.push_str(&format!("static void {}(void *);\n", hook));
            let ct = self.c_type(ty);
            let code = match op {
                "snapshot_drop" => self.snapshot_code("(*value)", ty, op),
                "snapshot_freeze" => self.snapshot_code("(*value)", ty, "freeze"),
                _ => self.ownership_code("(*value)", ty, op),
            };
            self.lifted_defs.push_str(&format!("static void {}(void *raw) {{ {} *value = raw;\n{}}}\n", hook, ct, code));
        }
        hook
    }

    fn ownership_kinds(&self, ty: &Ty) -> (bool, bool) {
        self.ownership_kinds_in(ty, &mut HashSet::new(), true)
    }

    fn ownership_kinds_in(&self, ty: &Ty, visiting: &mut HashSet<String>, cow: bool) -> (bool, bool) {
        fn union(a: (bool, bool), b: (bool, bool)) -> (bool, bool) {
            (a.0 || b.0, a.1 || b.1)
        }
        match ty {
            Ty::Protected(kind, _) => (true, *kind != Protection::Frozen),
            Ty::Shared(_) | Ty::Weak(_) | Ty::Fn(_, _) => (true, false),
            Ty::Struct(cn) if self.methods.contains_key(&(cn.clone(), "drop".into())) => (true, true),
            Ty::Own(_) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) => (true, true),
            Ty::Option(t) | Ty::Result(t) => self.ownership_kinds_in(t, visiting, cow),
            Ty::Set(_) => (cow, false),
            Ty::List(t) | Ty::Map(t, _) => {
                let (managed, affine) = self.ownership_kinds_in(t, visiting, cow);
                (cow || managed, affine)
            }
            Ty::Tuple(ts) => ts.iter().map(|t| self.ownership_kinds_in(t, visiting, cow)).fold((false, false), union),
            Ty::Struct(cn) | Ty::Enum(cn) => {
                if !visiting.insert(cn.clone()) { return (false, false); }
                let k = if let Some(si) = self.structs.get(cn) {
                    si.fields.iter().map(|f| self.ownership_kinds_in(&f.1, visiting, cow)).fold((false, false), union)
                } else if let Some(ei) = self.enums.get(cn) {
                    ei.variants.iter().flat_map(|v| &v.fields).map(|f| self.ownership_kinds_in(&f.1, visiting, cow)).fold((false, false), union)
                } else { (false, false) };
                visiting.remove(cn);
                k
            }
            _ => (false, false),
        }
    }

    fn requires_initializer(&self, ty: &Ty, visiting: &mut HashSet<String>) -> bool {
        if Self::has_niche(ty) { return true; }
        match ty {
            Ty::Tuple(ts) => ts.iter().any(|t| self.requires_initializer(t, visiting)),
            Ty::Struct(cn) | Ty::Enum(cn) => {
                if !visiting.insert(cn.clone()) { return false; }
                let required = self.structs.get(cn).map(|s| s.fields.iter().any(|f| self.requires_initializer(&f.1, visiting)))
                    .or_else(|| self.enums.get(cn).and_then(|e| e.variants.first()).map(|v| v.fields.iter().any(|f| self.requires_initializer(&f.1, visiting))))
                    .unwrap_or(false);
                visiting.remove(cn);
                required
            }
            _ => false,
        }
    }

    fn has_ownership(&self, ty: &Ty) -> bool { self.ownership_kinds(ty).0 }

    fn cleanup_size(ty: &Ty, place: &str) -> String {
        match ty {
            Ty::Struct(name) if !name.starts_with("m_std_") => "0".into(),
            Ty::Enum(_) | Ty::Tuple(_) => "0".into(),
            Ty::Result(inner) | Ty::Option(inner) => Self::cleanup_size(inner, place),
            _ => format!("sizeof({place})"),
        }
    }

    fn bind_local(&mut self, name: &str, ty: &Ty, init: &mut String) -> (String, String) {
        if !self.has_ownership(ty) { return (name.into(), String::new()); }
        let binding = if self.ownership_kinds_in(ty, &mut HashSet::new(), false).0 {
            self.needs_stack_probe = true;
            let slot = format!("{}_slot", name);
            let ct = self.c_type(ty);
            let hook = self.ownership_hook(ty, "drop");
            let size = Self::cleanup_size(ty, name);
            init.push_str(&format!("KeelCleanupNode *{slot} = keel_cleanup_bind({hook}, NULL, &{name}, {size});\n"));
            self.cleanup_scopes.last_mut().unwrap().cleanups.push(format!("keel_cleanup_run_slot({slot});\n"));
            let binding = format!("(*({ct} *){slot}->arg)");
            self.cleanup_slots.insert(binding.clone(), slot);
            binding
        } else {
            let drop = self.ownership_code(name, ty, "drop");
            self.cleanup_scopes.last_mut().unwrap().cleanups.push(drop);
            name.into()
        };
        (binding, "managed".into())
    }

    fn block_exits(block: &Block) -> bool {
        block.stmts.iter().any(|s| matches!(s, Stmt::Return(..) | Stmt::Break(_) | Stmt::Continue(_)))
    }

    fn owns_unwrap_receiver(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::Ident(name, _) if matches!(self.lookup_var(name), Some(local)
            if local.drop_skip_var == "managed" && self.ownership_kinds(&local.ty).1
                && matches!(local.ty, Ty::Option(_) | Ty::Result(_))))
    }

    fn expr_is_borrow(&self, expr: &Expr) -> bool {
        if self.owned_projections.contains(&(expr as *const Expr as usize)) { return false; }
        match expr {
            Expr::Ident(name, _) => name != "None",
            Expr::Field { .. } | Expr::Index { .. } => true,
            Expr::Call { callee, .. } => match callee.as_ref() {
                Expr::Field { obj, field, .. } => {
                    let ty = self.place_type(obj);
                    match field.as_str() {
                        "unbox" => matches!(ty, Ty::Boxed(_)),
                        "get" | "get_or" | "get_copy" => self.expr_is_borrow(obj) &&
                            matches!(ty, Ty::List(_) | Ty::Map(..) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::Shared(_) | Ty::Own(_)),
                        "unwrap" | "unwrap_or" => self.expr_is_borrow(obj) &&
                            !(field == "unwrap" && self.owns_unwrap_receiver(obj)),
                        _ => false,
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn emit_owned_expr(&mut self, expr: &Expr, hint: Option<&Ty>) -> Result<(String, String, Ty), String> {
        let (pre, value, ty) = self.emit_expr(expr, hint)?;
        self.take_expression(expr, pre, value, ty)
    }

    fn is_packed_field_place(&self, expr: &Expr) -> bool {
        let mut cur = expr;
        while let Expr::Field { obj, .. } = cur {
            let t = self.place_type(obj);
            let mut base = &t;
            loop {
                match base {
                    Ty::Own(i) | Ty::Shared(i) | Ty::Boxed(i) => base = i,
                    Ty::Protected(_, i) => base = i,
                    _ => break,
                }
            }
            if let Ty::Struct(c) = base {
                if self.structs.get(c).is_some_and(|s| s.is_packed) {
                    return true;
                }
            }
            cur = obj;
        }
        false
    }

    fn place_type(&self, expr: &Expr) -> Ty {
        match expr {
            Expr::Ident(name, _) => self.lookup_var(name).map(|v| v.ty).unwrap_or(Ty::Unknown),
            Expr::Field { obj, field, .. } => {
                let t = self.place_type(obj);
                let base = match &t { Ty::Own(i) | Ty::Shared(i) | Ty::Boxed(i) => i, Ty::Protected(k, i) if k.projects() => i, _ => &t };
                match base {
                    Ty::Struct(c) => self.structs.get(c).and_then(|s| s.fields.iter().find(|f| f.0 == *field)).map(|f| f.1.clone()).unwrap_or(Ty::Unknown),
                    Ty::Tuple(ts) => field.parse::<usize>().ok().and_then(|i| ts.get(i)).cloned().unwrap_or(Ty::Unknown),
                    _ => Ty::Unknown,
                }
            }
            Expr::Index { obj, .. } => match self.place_type(obj) {
                Ty::List(t) | Ty::Vec(t) => *t,
                _ => Ty::Unknown,
            },
            Expr::Call { callee, .. } => match callee.as_ref() {
                Expr::Field { obj, field, .. } if matches!(field.as_str(), "get" | "unwrap" | "get_or") => match self.place_type(obj) {
                    Ty::Option(t) | Ty::Result(t) | Ty::Own(t) | Ty::Shared(t) | Ty::List(t) | Ty::Vec(t) => *t,
                    Ty::HeapMap(t, _) if field == "get" && Self::has_niche(&t) => Ty::Option(t),
                    Ty::HeapMap(t, _) => *t,
                    _ => Ty::Unknown,
                },
                _ => Ty::Unknown,
            },
            _ => Ty::Unknown,
        }
    }

    fn heap_place(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Field { obj, .. } => matches!(self.place_type(obj), Ty::Own(_) | Ty::Shared(_)) || matches!(self.place_type(obj), Ty::Protected(k, _) if k.guard()) || self.heap_place(obj),
            Expr::Index { obj, .. } => matches!(self.place_type(obj), Ty::Vec(_)) || self.heap_place(obj),
            Expr::Call { callee, .. } => match callee.as_ref() {
                Expr::Field { obj, field, .. } if field == "get" => matches!(self.place_type(obj), Ty::Own(_) | Ty::Shared(_) | Ty::Vec(_) | Ty::HeapMap(..)),
                _ => false,
            },
            _ => false,
        }
    }

    fn readonly_receiver(&self, expr: &Expr) -> bool {
        matches!(self.place_type(expr), Ty::Shared(_) | Ty::Protected(Protection::RwReadGuard | Protection::Frozen, _))
            || matches!(expr, Expr::Ident(n, _) if self.lookup_var(n).is_some_and(|v| self.readonly_bindings.contains(&v.c_name)))
            || self.readonly_projection(expr)
    }

    fn readonly_projection(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Field { obj, .. } | Expr::Index { obj, .. } => self.readonly_receiver(obj),
            Expr::Call { callee, .. } => matches!(callee.as_ref(), Expr::Field { obj, field, .. }
                if matches!(field.as_str(), "get" | "get_or" | "unwrap") && self.readonly_receiver(obj)),
            _ => false,
        }
    }

    fn check_writable(&self, expr: &Expr) -> Result<(), String> {
        if self.readonly_projection(expr) {
            return Err("cannot mutate a read-only projection".to_string());
        }
        Ok(())
    }

    fn place_root(expr: &Expr) -> Option<&str> {
        match expr {
            Expr::Ident(name, _) => Some(name),
            Expr::Field { obj, .. } | Expr::Index { obj, .. } => Self::place_root(obj),
            Expr::Call { callee, .. } => match callee.as_ref() {
                Expr::Field { obj, .. } => Self::place_root(obj),
                _ => None,
            },
            _ => None,
        }
    }

    fn guard_resource(ty: &Ty) -> bool {
        match ty {
            Ty::Struct(n) => matches!(n.as_str(), "m_std_lmdb__Txn" | "m_std_lmdb__Cursor" | "m_std_sql__Tx" | "m_std_sql__Stmt"),
            Ty::Option(t) | Ty::Result(t) => Self::guard_resource(t),
            _ => false,
        }
    }

    fn check_persisted_transfer(&self, expr: &Expr, ty: &Ty) -> Result<(), String> {
        if !self.string_loan_sources(expr).is_empty() && !self.concurrency_safe(ty, Concurrency::PersistentCopy) {
            match (expr, ty) {
                (Expr::StructLit { fields, .. }, Ty::Struct(n)) => {
                    for (name, child) in fields {
                        if let Some(f) = self.structs[n].fields.iter().find(|f| f.0 == *name) {
                            self.check_persisted_transfer(child, &f.1)?;
                        }
                    }
                }
                (Expr::TupleLit { elems, .. }, Ty::Tuple(types)) => {
                    for (child, t) in elems.iter().zip(types) { self.check_persisted_transfer(child, t)?; }
                }
                _ => return Err("cannot store a borrowed view in persistent storage".into()),
            }
        }
        Ok(())
    }

    fn invalidate_guard_views(&mut self, expr: &Expr) {
        if let Some(guard) = Self::place_root(expr).and_then(|n| self.lookup_var(n)) {
            for (name, sources) in &self.string_loans {
                if sources.contains(&guard.c_name) { self.moved.insert(name.clone()); }
            }
        }
    }

    fn check_guard_resources(&self, guard: &Expr) -> Result<(), String> {
        if let Some(owner) = Self::place_root(guard).and_then(|n| self.lookup_var(n)) {
            for v in self.scopes.iter().flat_map(|s| s.values()) {
                if Self::guard_resource(&v.ty) && !self.moved.contains(&v.c_name)
                    && self.string_loans.get(&v.c_name).is_some_and(|src| src.contains(&owner.c_name)) {
                    return Err("borrowed resource is still live when releasing its guard".into());
                }
            }
        }
        Ok(())
    }

    fn string_loan_sources(&self, expr: &Expr) -> HashSet<String> {
        if let Some(sources) = self.string_loan_exprs.get(&(expr as *const Expr as usize)) {
            return sources.clone();
        }
        let mut sources = HashSet::new();
        match expr {
            Expr::Ident(name, _) => {
                if let Some(local) = self.lookup_var(name) {
                    if let Some(origins) = self.string_loans.get(&local.c_name) { sources.extend(origins.iter().cloned()); }
                }
            }
            Expr::Field { obj, .. } | Expr::Index { obj, .. } => {
                if matches!(self.place_type(expr), Ty::Str | Ty::Bytes)
                    && matches!(self.place_type(obj), Ty::Own(_) | Ty::Vec(_)) {
                    if let Some(root) = Self::place_root(obj).and_then(|n| self.lookup_var(n)) { sources.insert(root.c_name); }
                }
                if !matches!(self.place_type(obj), Ty::Shared(_)) { sources.extend(self.string_loan_sources(obj)); }
            }
            Expr::Call { callee, args, .. } => match callee.as_ref() {
                Expr::Ident(name, _) if matches!(name.as_str(), "Some" | "Ok" | "ok") => {
                    for a in args { sources.extend(self.string_loan_sources(&a.value)); }
                }
                Expr::Field { obj, field, .. } => {
                    if field == "new" && matches!(obj.as_ref(), Expr::Ident(base, _) if base == "Box") {
                        for a in args { sources.extend(self.string_loan_sources(&a.value)); }
                    }
                    if field == "get" && matches!(self.place_type(obj), Ty::Own(t) | Ty::Vec(t) if matches!(*t, Ty::Str | Ty::Bytes)) {
                        if let Some(root) = Self::place_root(obj).and_then(|n| self.lookup_var(n)) { sources.insert(root.c_name); }
                    }
                    if matches!(field.as_str(), "slice" | "as_str" | "as_bytes" | "trim" | "unwrap" | "unwrap_or" | "get" | "unbox"
                        | "keys" | "values" | "to_list")
                        && !matches!(self.place_type(obj), Ty::Shared(_)) {
                        sources.extend(self.string_loan_sources(obj));
                    }
                    if field == "unwrap_or" {
                        for a in args { sources.extend(self.string_loan_sources(&a.value)); }
                    }
                }
                _ => {}
            },
            Expr::StructLit { fields, .. } => for (_, value) in fields { sources.extend(self.string_loan_sources(value)); },
            Expr::TupleLit { elems, .. } | Expr::ListLit { elems, .. } => for e in elems { sources.extend(self.string_loan_sources(e)); },
            Expr::Block(b) | Expr::Unsafe(b) | Expr::Arena { body: b, .. } => {
                if let Some(tail) = &b.tail { sources.extend(self.string_loan_sources(tail)); }
            }
            Expr::If { then_blk, else_blk, .. } | Expr::IfLet { then_blk, else_blk, .. } => {
                if let Some(tail) = &then_blk.tail { sources.extend(self.string_loan_sources(tail)); }
                if let Some(tail) = else_blk.as_ref().and_then(|b| b.tail.as_ref()) { sources.extend(self.string_loan_sources(tail)); }
            }
            Expr::Match { arms, .. } => for arm in arms { sources.extend(self.string_loan_sources(&arm.body)); },
            Expr::Coalesce { left, right, .. } => {
                sources.extend(self.string_loan_sources(left));
                sources.extend(self.string_loan_sources(right));
            }
            Expr::Try { expr, .. } => sources.extend(self.string_loan_sources(expr)),
            _ => {}
        }
        sources
    }

    fn type_carries_string(&self, ty: &Ty, visiting: &mut HashSet<String>) -> bool {
        match ty {
            Ty::Str | Ty::Bytes | Ty::Set(false) | Ty::Map(_, false) => true,
            Ty::Option(t) | Ty::Result(t) | Ty::List(t) | Ty::Map(t, true) | Ty::Boxed(t) => self.type_carries_string(t, visiting),
            Ty::Tuple(ts) => ts.iter().any(|t| self.type_carries_string(t, visiting)),
            Ty::Struct(cn) | Ty::Enum(cn) => {
                if !visiting.insert(cn.clone()) { return false; }
                let found = self.structs.get(cn).map(|s| s.fields.iter().any(|f| self.type_carries_string(&f.1, visiting)))
                    .or_else(|| self.enums.get(cn).map(|e| e.variants.iter().flat_map(|v| &v.fields).any(|f| self.type_carries_string(&f.1, visiting))))
                    .unwrap_or(false);
                visiting.remove(cn);
                found
            }
            _ => false,
        }
    }

    fn bind_string_loan(&mut self, target: &Expr, value: &Expr) -> Result<(), String> {
        let sources = self.string_loan_sources(value);
        if let Some(root) = Self::place_root(target) {
            if let Some(local) = self.lookup_var(root) {
                let target_level = self.scopes.iter().rposition(|scope| scope.get(root).map(|l| l.c_name == local.c_name).unwrap_or(false)).unwrap();
                if !sources.is_empty() && (local.is_ptr || self.scopes.iter().skip(target_level + 1)
                    .any(|scope| scope.values().any(|v| sources.contains(&v.c_name)))) {
                    return Err("cannot store borrowed string view past its owner; use .copy()".to_string());
                }
                // Union across assignments so either arm of a conditional keeps the loan visible.
                if !sources.is_empty() { self.string_loans.entry(local.c_name).or_default().extend(sources); }
            }
        }
        Ok(())
    }

    fn check_string_escape(&self, expr: &Expr, function_exit: bool) -> Result<(), String> {
        let sources = self.string_loan_sources(expr);
        if !sources.is_empty() && (function_exit ||
            self.scopes.last().unwrap().values().any(|v| sources.contains(&v.c_name))) {
            return Err("borrowed string view cannot escape its owner; use .copy()".to_string());
        }
        Ok(())
    }

    fn borrow_affine_projection(&self, expr: &Expr, ty: &Ty) -> bool {
        self.ownership_kinds(ty).1 && match expr {
            Expr::Field { .. } | Expr::Index { .. } => true,
            Expr::Call { callee, .. } => matches!(callee.as_ref(), Expr::Field { field, .. } if matches!(field.as_str(), "get" | "get_or")),
            _ => false,
        }
    }

    fn take_expression(&mut self, expr: &Expr, mut pre: String, value: String, ty: Ty) -> Result<(String, String, Ty), String> {
        let (managed, affine) = self.ownership_kinds(&ty);
        if self.expr_is_borrow(expr) && self.protected_origin(expr) &&
            matches!(expr, Expr::Field { .. } | Expr::Index { .. }) && !affine {
            return self.finish_protected((pre, value, ty), "", true);
        }
        if !managed || !self.expr_is_borrow(expr) { return Ok((pre, value, ty)); }
        let tmp = format!("__owned_{}", self.next_tmp());
        let ct = self.c_type(&ty);
        pre.push_str(&format!("{} {} = {};\n", ct, tmp, value));
        if affine {
            if let Expr::Ident(name, _) = expr {
                let local = self.lookup_var(name);
                if !matches!(local, Some(ref l) if !l.is_ptr && l.drop_skip_var == "managed") {
                    return Err(format!("cannot move borrowed affine value '{}'", name));
                }
                let local = local.unwrap();
                if let Some(slot) = self.cleanup_slots.get(&local.c_name) { pre.push_str(&format!("{}->moved = true;\n", slot)); }
                self.moved.insert(local.c_name);
                pre.push_str(&format!("memset(&{0}, 0, sizeof({0}));\n", value));
            } else if let Expr::Call { callee, .. } = expr {
                if let Expr::Field { obj, field, .. } = callee.as_ref() {
                    if field != "unwrap" || !matches!(obj.as_ref(), Expr::Ident(name, _) if matches!(self.lookup_var(name), Some(l) if l.drop_skip_var == "managed")) {
                        return Err("cannot move affine value out of a borrow".to_string());
                    }
                    if let Expr::Ident(name, _) = obj.as_ref() {
                        let source = self.lookup_var(name).unwrap().c_name;
                        if let Some(slot) = self.cleanup_slots.get(&source) { pre.push_str(&format!("{}->moved = true;\n", slot)); }
                        self.moved.insert(source.clone());
                        pre.push_str(&format!("memset(&{0}, 0, sizeof({0}));\n", source));
                    }
                }
            } else {
                return Err("cannot move affine value out of a borrow".to_string());
            }
        } else {
            pre.push_str(&self.ownership_code(&tmp, &ty, "retain"));
        }
        Ok((pre, tmp, ty))
    }

    fn resolve_type(&self, mod_idx: usize, te: &TypeExpr) -> Ty {
        match te {
            TypeExpr::Unit => Ty::Unit,
            TypeExpr::Option(inner) => Ty::Option(Box::new(self.resolve_type(mod_idx, inner))),
            TypeExpr::Result(inner, _) => Ty::Result(Box::new(self.resolve_type(mod_idx, inner))),
            TypeExpr::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| self.resolve_type(mod_idx, e)).collect()),
            TypeExpr::Fn(params, ret) => Ty::Fn(
                params.iter().map(|p| self.resolve_type(mod_idx, p)).collect(),
                Box::new(self.resolve_type(mod_idx, ret)),
            ),
            TypeExpr::Named(name, args) => {
                if args.is_empty() {
                    if let Some(bound) = self.type_env.get(name) {
                        return bound.clone();
                    }
                }
                match name.as_str() {
                    "Int" | "Int64" | "Timestamp" | "Duration" => Ty::Int,
                    "U16" | "UInt16" => Ty::U16,
                    "U32" | "UInt32" => Ty::U32,
                    "U64" | "UInt64" => Ty::U64,
                    "U128" | "UInt128" => Ty::U128,
                    "Float" | "Float64" => Ty::Float,
                    "Bool" => Ty::Bool,
                    "Byte" | "U8" | "UInt8" => Ty::Byte,
                    "String" | "Uuid" => Ty::Str,
                    "Bytes" => Ty::Bytes,
                    "Unit" => Ty::Unit,
                    "Buf" => Ty::Buf,
                    "Err" | "KeelErr" => Ty::Err,
                    n if Protection::from_name(n).is_some() => Ty::Protected(Protection::from_name(n).unwrap(), Box::new(args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Unknown))),
                    "List" => {
                        let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                        Ty::List(Box::new(t))
                    }
                    "Map" => {
                        let v = args.last().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Str);
                        let int = args.len() > 1 && self.resolve_type(mod_idx, &args[0]) == Ty::Int;
                        Ty::Map(Box::new(v), int)
                    }
                    "Set" => Ty::Set(args.first().is_some_and(|a| self.resolve_type(mod_idx, a) == Ty::Int)),
                    "Box" => {
                        let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                        Ty::Boxed(Box::new(t))
                    }
                    "Own" | "Weak" => {
                        let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Unknown);
                        if name == "Own" { Ty::Own(Box::new(t)) } else { Ty::Weak(Box::new(t)) }
                    }
                    "Shared" => {
                        let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                        Ty::Shared(Box::new(t))
                    }
                    "Vec" => {
                        let t = args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                        Ty::Vec(Box::new(t))
                    }
                    "HeapMap" => {
                        let v = args.last().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Int);
                        let int = args.first().map(|a| self.resolve_type(mod_idx, a) == Ty::Int).unwrap_or(false);
                        Ty::HeapMap(Box::new(v), int)
                    }
                    "HeapSet" => Ty::HeapSet(Box::new(args.first().map(|a| self.resolve_type(mod_idx, a)).unwrap_or(Ty::Str))),
                    _ => {
                        // Qualified name like http.Request or sql.Db
                        if let Some((m_part, t_part)) = name.split_once('.') {
                            if let Some(&target_mod) = self.mod_alias_lookup.get(&(mod_idx, m_part.to_string())) {
                                if self.prog.modules[target_mod].logical_name == "std.sync" &&
                                    matches!(t_part, "Mutex" | "RwLock" | "MutexGuard" | "RwReadGuard" | "RwWriteGuard") {
                                    self.type_error.replace(Some(format!("unknown type '{}'", name)));
                                    return Ty::Unknown;
                                }
                                if let Some((cn, kind)) = self.type_lookup.get(&(target_mod, t_part.to_string())) {
                                    return match kind {
                                        TypeKind::Enum => Ty::Enum(cn.clone()),
                                        TypeKind::Struct => Ty::Struct(cn.clone()),
                                        TypeKind::Newtype => Ty::Newtype(cn.clone()),
                                        TypeKind::Opaque => Ty::Opaque(cn.clone()),
                                    };
                                }
                            }
                        }
                        if let Some((cn, kind)) = self.type_lookup.get(&(mod_idx, name.clone())) {
                            return match kind {
                                TypeKind::Enum => Ty::Enum(cn.clone()),
                                TypeKind::Struct => Ty::Struct(cn.clone()),
                                TypeKind::Newtype => Ty::Newtype(cn.clone()),
                                TypeKind::Opaque => Ty::Opaque(cn.clone()),
                            };
                        }
                        // Fallback search all modules
                        for idx in 0..self.prog.modules.len() {
                            if let Some((cn, kind)) = self.type_lookup.get(&(idx, name.clone())) {
                                return match kind {
                                    TypeKind::Enum => Ty::Enum(cn.clone()),
                                    TypeKind::Struct => Ty::Struct(cn.clone()),
                                    TypeKind::Newtype => Ty::Newtype(cn.clone()),
                                    TypeKind::Opaque => Ty::Opaque(cn.clone()),
                                };
                            }
                        }
                        Ty::Int
                    }
                }
            }
        }
    }

    fn resolve_cap(&self, mod_idx: usize, name: &str) -> Option<CapInfo> {
        if let Some((m_part, c_part)) = name.split_once('.') {
            if let Some(&target_mod) = self.mod_alias_lookup.get(&(mod_idx, m_part.to_string())) {
                if let Some(fq) = self.cap_lookup.get(&(target_mod, c_part.to_string())) {
                    return self.caps.get(fq).cloned();
                }
            }
            return None;
        }
        if let Some(fq) = self.cap_lookup.get(&(mod_idx, name.to_string())) {
            return self.caps.get(fq).cloned();
        }
        None
    }

    fn collect_symbols(&mut self) -> Result<(), String> {
        // Map logical module names to indices
        let mut mod_by_logical: HashMap<String, usize> = HashMap::new();
        for (i, m) in self.prog.modules.iter().enumerate() {
            mod_by_logical.insert(m.logical_name.clone(), i);
        }

        // Pass 1: Register all types, module aliases, functions, capabilities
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
                        self.type_lookup.insert((i, s.name.clone()), (cn, TypeKind::Struct));
                    }
                    Item::Enum(e) => {
                        let cn = format!("{}{}", m.c_prefix, e.name);
                        self.type_lookup.insert((i, e.name.clone()), (cn, TypeKind::Enum));
                    }
                    Item::OpaqueType(ot) => {
                        let cn = format!("{}{}", m.c_prefix, ot.name);
                        self.type_lookup.insert((i, ot.name.clone()), (cn, TypeKind::Opaque));
                    }
                    Item::TypeAlias(ta) => {
                        let cn = format!("{}{}", m.c_prefix, ta.name);
                        self.type_lookup.insert((i, ta.name.clone()), (cn, TypeKind::Newtype));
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
                        self.fn_lookup.insert((i, ef.name.clone()), format!("{}{}", m.c_prefix, ef.name));
                    }
                    Item::Capability(c) => {
                        let fq = format!("{}{}", m.c_prefix, c.name);
                        self.cap_lookup.insert((i, c.name.clone()), fq);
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
                            if let Some(c) = self.cap_lookup.get(&(target_idx, sym.clone())).cloned() {
                                self.cap_lookup.insert((i, sym.clone()), c);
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
                                Item::Enum(e) if e.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, e.name.clone())).cloned() {
                                        self.type_lookup.entry((i, e.name.clone())).or_insert(t);
                                    }
                                }
                                Item::OpaqueType(ot) if ot.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, ot.name.clone())).cloned() {
                                        self.type_lookup.entry((i, ot.name.clone())).or_insert(t);
                                    }
                                }
                                Item::TypeAlias(ta) if ta.is_pub => {
                                    if let Some(t) = self.type_lookup.get(&(target_idx, ta.name.clone())).cloned() {
                                        self.type_lookup.entry((i, ta.name.clone())).or_insert(t);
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
                                Item::Capability(c) if c.is_pub => {
                                    if let Some(cv) = self.cap_lookup.get(&(target_idx, c.name.clone())).cloned() {
                                        self.cap_lookup.entry((i, c.name.clone())).or_insert(cv);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // Pass 1c: Resolve newtype base types before structs/fns reference them
        for (i, m) in self.prog.modules.iter().enumerate() {
            for item in &m.file.items {
                if let Item::TypeAlias(ta) = item {
                    let cn = format!("{}{}", m.c_prefix, ta.name);
                    let base = self.resolve_type(i, &ta.target);
                    self.newtypes.insert(cn, base);
                }
            }
        }

        // Pass 2: Resolve struct fields, enum variants, function & method signatures, capabilities
        for (i, m) in self.prog.modules.iter().enumerate() {
            for item in &m.file.items {
                match item {
                    Item::Struct(s) => {
                        let cn = format!("{}{}", m.c_prefix, s.name);
                        let is_packed = s.attrs.iter().any(|a| a.name == "packed");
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
                                is_packed,
                                fields,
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
                    Item::Capability(c) => {
                        let fq = format!("{}{}", m.c_prefix, c.name);
                        let cid = *self.prog.cap_ids.get(&fq).unwrap_or(&1);
                        let ty = self.resolve_type(i, &c.ty);
                        self.caps.insert(
                            fq,
                            CapInfo {
                                id: cid,
                                ty,
                                display_name: c.name.clone(),
                            },
                        );
                    }
                    Item::Fn(f) => {
                        let cn = self.fn_lookup.get(&(i, f.name.clone())).unwrap().clone();
                        if !f.type_params.is_empty() {
                            self.generic_fns.insert(cn, (i, f.clone()));
                            continue;
                        }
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
                                is_unsafe: f.attrs.iter().any(|a| a.name == "unsafe"),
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
                        let key = self.fn_lookup[&(i, ef.name.clone())].clone();
                        self.fns.insert(
                            key,
                            FnSig {
                                c_name: ef.c_name.clone(),
                                params,
                                ret,
                                is_fallible: false,
                                is_extern: true,
                                is_unsafe: ef.attrs.iter().any(|a| a.name == "unsafe"),
                            },
                        );
                    }
                    Item::Impl(imp) => {
                        let (target_cn, tkind) = self
                            .type_lookup
                            .get(&(i, imp.target.clone()))
                            .cloned()
                            .unwrap_or_else(|| (format!("{}{}", m.c_prefix, imp.target), TypeKind::Struct));
                        let self_ty = match tkind {
                            TypeKind::Enum => Ty::Enum(target_cn.clone()),
                            TypeKind::Struct => Ty::Struct(target_cn.clone()),
                            TypeKind::Newtype => Ty::Newtype(target_cn.clone()),
                            TypeKind::Opaque => Ty::Opaque(target_cn.clone()),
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
                                is_unsafe: meth.attrs.iter().any(|a| a.name == "unsafe"),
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
        // First emit all function bodies and tests so that all
        // `needed_tuples`, `needed_opts`, `needed_results`, `lifted_decls`, `lifted_defs` are discovered.
        let mut fn_protos = String::new();
        let mut fn_bodies = String::new();
        let mut const_defs = String::new();
        let mut const_inits = String::new();
        let mut test_fns: Vec<(String, String)> = Vec::new();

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
                        self.moved.clear();
                        self.string_loans.clear();
                        self.string_loan_exprs.clear();
                        self.scopes.push(HashMap::new());
                        self.cleanup_scopes.clear();
                        self.cleanup_scopes.push(CleanupScope {
                            cleanups: Vec::new(),
                            is_loop: false,
                        });
                        let (pre, expr_c, _) = self.emit_expr(&c.value, Some(&ty))?;
                        const_inits.push_str(&format!("    {{ {} {} = {}; }}\n", pre, cn, expr_c));
                    }
                    Item::Fn(f) => {
                        if !f.type_params.is_empty() {
                            continue;
                        }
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
                            .unwrap_or_else(|| (format!("{}{}", prefix, imp.target), TypeKind::Struct));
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
                            is_unsafe: false,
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

static inline KeelErr keel_err_simple(KeelStr msg) {
    return (KeelErr){ .kind = 1, .http_status = 500, .code = KEEL_STR("ERR"), .public_msg = msg, .internal_msg = msg, .payload = 0 };
}

static inline KeelErr keel_err_http(int32_t status, KeelStr code, KeelStr pub_msg, KeelStr int_msg) {
    return (KeelErr){ .kind = 2, .http_status = status, .code = code, .public_msg = pub_msg, .internal_msg = int_msg, .payload = 0 };
}

static KeelList keel_str_split(KeelStr s, KeelStr sep) {
    KeelList out = keel_list_new((int32_t)sizeof(KeelStr), 8);
    if (sep.len == 0) {
        keel_list_push_sized(&out, &s, (int32_t)sizeof(KeelStr));
        return out;
    }
    int64_t pos = 0;
    while (pos <= s.len) {
        int64_t idx = keel_str_index_of(s, sep, pos);
        if (idx < 0) {
            KeelStr part = keel_str_slice(s, pos, s.len);
            keel_list_push_sized(&out, &part, (int32_t)sizeof(KeelStr));
            break;
        }
        KeelStr part = keel_str_slice(s, pos, idx);
        keel_list_push_sized(&out, &part, (int32_t)sizeof(KeelStr));
        pos = idx + sep.len;
    }
    return out;
}

static KeelStr keel_list_join(KeelList l, KeelStr sep) {
    KeelBuf *b = keel_buf_new(64);
    int64_t n = keel_list_len(l);
    for (int64_t i = 0; i < n; i++) {
        if (i > 0) keel_buf_push_str(b, sep);
        KeelStr item = *(KeelStr *)keel_list_get_ptr_sized(l, i, (int32_t)sizeof(KeelStr));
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

        // 1b. Pre-register any Tuple/Option/Result types referenced in struct/enum fields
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

        // 2a. Emit primitive Opt wrappers that don't mention tuples
        let opts_clone = self.needed_opts.clone();
        for (oname, inner) in &opts_clone {
            if !self.ty_mentions_user_type(inner) && !self.ty_mentions_tuple(inner) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ bool is_some; {} val; }} {};\n", it, oname));
            }
        }
        // 2b. Emit primitive tuple typedefs (insertion order guarantees nested tuples are inner-first)
        let tuples_clone = self.needed_tuples.clone();
        for (tname, elems) in &tuples_clone {
            if !elems.iter().any(|e| self.ty_mentions_user_type(e)) {
                c.push_str("typedef struct { ");
                for (idx, e) in elems.iter().enumerate() {
                    let ect = self.c_type(e);
                    c.push_str(&format!("{} f{}; ", ect, idx));
                }
                c.push_str(&format!("}} {};\n", tname));
            }
        }
        // 2c. Emit primitive Opt wrappers that mention tuples
        for (oname, inner) in &opts_clone {
            if !self.ty_mentions_user_type(inner) && self.ty_mentions_tuple(inner) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ bool is_some; {} val; }} {};\n", it, oname));
            }
        }
        c.push('\n');

        // 3. Emit struct & enum definitions in topological dependency order
        let ordered_types = self.topo_sort_types();
        for tname in &ordered_types {
            if let Some(si) = self.structs.get(tname).cloned() {
                if si.is_packed {
                    for (fname, fty, _, _) in &si.fields {
                        if !self.is_packed_pod_ty(fty) {
                            return Err(format!("@packed struct '{}' field '{}' has non-POD type {:?}", si.keel_name, fname, fty));
                        }
                    }
                    c.push_str(&format!("struct __attribute__((packed)) {} {{\n", si.c_name));
                } else {
                    c.push_str(&format!("struct {} {{\n", si.c_name));
                }
                if si.fields.is_empty() {
                    c.push_str("    uint8_t _empty;\n");
                } else {
                    for (fname, fty, _, _) in &si.fields {
                        let ct = self.c_type(fty);
                        c.push_str(&format!("    {} {};\n", ct, fname));
                    }
                }
                c.push_str("};\n");
                if si.is_packed {
                    c.push_str(&format!(
                        "static inline {0} __keel_from_slab_{0}(int64_t h, int64_t off) {{ {0} v; memcpy(&v, keel_slab_ptr_checked(h, off, (int64_t)sizeof({0})), sizeof({0})); return v; }}\n",
                        si.c_name
                    ));
                    c.push_str(&format!(
                        "static inline {0} __keel_from_bytes_{0}(KeelStr s, int64_t off) {{ {0} v; memcpy(&v, keel_str_ptr_checked(s, off, (int64_t)sizeof({0})), sizeof({0})); return v; }}\n",
                        si.c_name
                    ));
                    c.push_str(&format!(
                        "static inline void __keel_to_slab_{0}({0} v, int64_t h, int64_t off) {{ memcpy(keel_slab_ptr_checked(h, off, (int64_t)sizeof({0})), &v, sizeof({0})); }}\n",
                        si.c_name
                    ));
                }
                c.push('\n');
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

        // 4. Emit remaining Option, Tuple, and Result wrapper typedefs
        for (oname, inner) in &opts_clone {
            if self.ty_mentions_user_type(inner) && !self.ty_mentions_tuple(inner) {
                let it = self.c_type(inner);
                c.push_str(&format!("typedef struct {{ bool is_some; {} val; }} {};\n", it, oname));
            }
        }
        for (tname, elems) in &tuples_clone {
            if elems.iter().any(|e| self.ty_mentions_user_type(e)) {
                c.push_str("typedef struct { ");
                for (idx, e) in elems.iter().enumerate() {
                    let ect = self.c_type(e);
                    c.push_str(&format!("{} f{}; ", ect, idx));
                }
                c.push_str(&format!("}} {};\n", tname));
            }
        }
        for (oname, inner) in &opts_clone {
            if self.ty_mentions_user_type(inner) && self.ty_mentions_tuple(inner) {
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
                    "    {{\n        {}();\n        keel_arena_reset_current();\n        printf(\"  [PASS] %s\\n\", \"{}\");\n        passed++;\n    }}\n",
                    tcn, esc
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
            Ty::Newtype(c) => {
                let b = self.newtype_base(c);
                self.visit_ty_deps(&b, visited, order);
            }
            Ty::Tuple(es) => {
                for e in es {
                    self.visit_ty_deps(e, visited, order);
                }
            }
            Ty::Option(i) | Ty::Result(i) => self.visit_ty_deps(i, visited, order),
            _ => {}
        }
    }

    fn emit_fn(&mut self, sig: &FnSig, body: &Block) -> Result<(String, String), String> {
        let ret_c = self.c_type(&sig.ret);
        self.needs_stack_probe = self.ownership_kinds_in(&sig.ret, &mut HashSet::new(), false).0;
        let mut param_strs = Vec::new();
        self.scopes.clear();
        self.moved.clear();
        self.string_loans.clear();
        self.string_loan_exprs.clear();
        self.scopes.push(HashMap::new());
        self.cleanup_scopes.clear();
        self.cleanup_scopes.push(CleanupScope {
            cleanups: Vec::new(),
            is_loop: false,
        });

        self.inout_persist.clear();
        for param in &sig.params {
            let (pname, pty, is_mut, is_inout) = param;
            let p_ct = self.c_type(pty);
            let c_pname = sanitize_c_ident(pname);
            if self.readonly_params.contains(&(sig.c_name.clone(), pname.clone())) {
                self.readonly_bindings.insert(c_pname.clone());
            } else {
                self.readonly_bindings.remove(&c_pname);
            }
            if *is_inout || (*is_mut && pname == "self") {
                param_strs.push(format!("{} *{}", p_ct, c_pname));
                if Self::inout_persists(param) {
                    let flag = format!("__persist_{}", c_pname);
                    param_strs.push(format!("bool {}", flag));
                    self.inout_persist.insert(c_pname.clone(), flag);
                }
                self.scopes.last_mut().unwrap().insert(
                    pname.clone(),
                    LocalVar {
                        c_name: c_pname,
                        ty: pty.clone(),
                        is_mut: true,
                        is_ptr: true,
                        drop_skip_var: String::new(),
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
                        drop_skip_var: String::new(),
                    },
                );
            }
        }
        self.heap_receiver = Self::has_heap_receiver(sig);
        if self.heap_receiver { param_strs.push("bool __heap_self".to_string()); }
        let params_c = if param_strs.is_empty() {
            "void".to_string()
        } else {
            param_strs.join(", ")
        };

        let header = format!("static {} {}({})", ret_c, sig.c_name, params_c);
        let proto = format!("{};\n", header);

        self.cur_fn_ret = sig.ret.clone();
        self.cur_fn_fallible = sig.is_fallible;
        self.unsafe_context = sig.is_unsafe;

        let (blk_code, tail_expr, tail_ty) = self.emit_block(body, Some(&sig.ret))?;
        self.cleanup_scopes.pop();
        let mut fn_c = format!("{} {{\n", header);
        if self.needs_stack_probe { fn_c.push_str("keel_stack_probe();\n"); }
        fn_c.push_str(&blk_code);
        if let Some(te) = tail_expr {
            if sig.ret == Ty::Unit {
                fn_c.push_str(&format!("    (void)({});\n    return 0;\n", te));
            } else {
                let final_val = self.coerce_ret(te, &tail_ty, &sig.ret);
                fn_c.push_str(&format!("    return {};\n", final_val));
            }
        } else if sig.ret == Ty::Unit {
            fn_c.push_str("    return 0;\n");
        } else if sig.is_fallible && matches!(&sig.ret, Ty::Result(inner) if **inner == Ty::Unit) {
            fn_c.push_str(&format!("    return ({}){{ .is_ok = true, .ok = 0 }};\n", ret_c));
        }
        fn_c.push_str("}\n\n");
        Ok((proto, fn_c))
    }

    fn emit_all_cleanups(&self) -> String {
        let mut out = String::new();
        for cs in self.cleanup_scopes.iter().rev() {
            for c in cs.cleanups.iter().rev() {
                out.push_str(c);
            }
        }
        out
    }

    fn emit_loop_cleanups(&self) -> String {
        let mut loop_idx = None;
        for (i, cs) in self.cleanup_scopes.iter().enumerate().rev() {
            if cs.is_loop {
                loop_idx = Some(i);
                break;
            }
        }
        let mut out = String::new();
        if let Some(idx) = loop_idx {
            for cs in self.cleanup_scopes[idx..].iter().rev() {
                for c in cs.cleanups.iter().rev() {
                    out.push_str(c);
                }
            }
        }
        out
    }

    fn mark_moved_any(&self, expr: &Expr) -> String {
        match expr {
            Expr::Ident(name, _) => {
                if let Some(lv) = self.lookup_var(name) {
                    if !lv.drop_skip_var.is_empty() && lv.drop_skip_var != "managed" {
                        return format!("{} = true;\n", lv.drop_skip_var);
                    }
                }
                String::new()
            }
            Expr::Call { callee, args, .. } => {
                if let Expr::Ident(fn_name, _) = callee.as_ref() {
                    if (fn_name == "ok" || fn_name == "Some") && args.len() == 1 {
                        return self.mark_moved_any(&args[0].value);
                    }
                }
                String::new()
            }
            Expr::StructLit { fields, .. } => {
                let mut out = String::new();
                for (_, fe) in fields {
                    out.push_str(&self.mark_moved_any(fe));
                }
                out
            }
            Expr::TupleLit { elems, .. } => {
                let mut out = String::new();
                for fe in elems {
                    out.push_str(&self.mark_moved_any(fe));
                }
                out
            }
            _ => String::new(),
        }
    }

    fn ty_uses_arena(&self, ty: &Ty) -> bool {
        let mut visited = HashSet::new();
        self.ty_uses_arena_rec(ty, &mut visited)
    }

    fn heap_can_own(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Str | Ty::Bytes => true,
            Ty::Struct(cn) => self.structs.get(cn).map(|s|
                s.fields.iter().all(|f| matches!(f.1, Ty::Str | Ty::Bytes) || !self.ty_uses_arena(&f.1))
            ).unwrap_or(false),
            _ => !self.ty_uses_arena(ty),
        }
    }

    fn check_heap_element(&self, ty: &Ty) -> Result<(), String> {
        if !matches!(ty, Ty::Str | Ty::Bytes) && self.ty_uses_arena(ty) {
            return Err("heap container cannot own nested arena storage".to_string());
        }
        Ok(())
    }

    fn ty_uses_arena_rec(&self, ty: &Ty, visited: &mut HashSet<String>) -> bool {
        match ty {
            Ty::Str | Ty::Bytes | Ty::Err | Ty::Buf | Ty::Fn(_, _) | Ty::List(_) | Ty::Map(..) | Ty::Set(_) | Ty::Boxed(_) | Ty::Result(_) => true,
            Ty::Option(inner) => self.ty_uses_arena_rec(inner, visited),
            Ty::Newtype(cn) => {
                let b = self.newtype_base(cn);
                self.ty_uses_arena_rec(&b, visited)
            }
            Ty::Tuple(es) => es.iter().any(|e| self.ty_uses_arena_rec(e, visited)),
            Ty::Struct(scn) => {
                if !visited.insert(scn.clone()) {
                    return false;
                }
                if let Some(si) = self.structs.get(scn) {
                    for (_, fty, _, _) in &si.fields {
                        if self.ty_uses_arena_rec(fty, visited) {
                            return true;
                        }
                    }
                }
                false
            }
            Ty::Enum(ecn) => {
                if !visited.insert(ecn.clone()) {
                    return false;
                }
                if let Some(ei) = self.enums.get(ecn) {
                    for v in &ei.variants {
                        for (_, fty, _) in &v.fields {
                            if self.ty_uses_arena_rec(fty, visited) {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn check_nominal_compat(&self, expected: &Ty, actual: &Ty, line: usize) -> Result<(), String> {
        if *expected == Ty::Unknown || *actual == Ty::Unknown || expected == actual {
            return Ok(());
        }
        // Unwrap Option/Result wrappers when coercing T -> Option[T] or T -> Result[T]
        if let Ty::Option(inner) = expected {
            if !matches!(actual, Ty::Option(_)) {
                return self.check_nominal_compat(inner, actual, line);
            }
        }
        if let Ty::Result(inner) = expected {
            if !matches!(actual, Ty::Result(_)) {
                return self.check_nominal_compat(inner, actual, line);
            }
        }
        if (self.has_ownership(expected) || self.has_ownership(actual)) && !matches!((expected, actual), (Ty::Fn(_, _), Ty::Fn(_, _))) || contains_opaque(expected) || contains_opaque(actual) || matches!(expected, Ty::Newtype(_)) || matches!(actual, Ty::Newtype(_)) {
            let file = &self.prog.modules[self.cur_mod].file.path;
            let loc = if line == 0 { file.clone() } else { format!("{}:{}", file, line) };
            return Err(format!("{}: nominal type mismatch: expected {:?}, got {:?}", loc, expected, actual));
        }
        if (*expected == Ty::Bytes && *actual == Ty::Str) || (*expected == Ty::Str && *actual == Ty::Bytes) {
            return Err(format!(
                "{}:{}: type mismatch: expected {:?}, got {:?} (use .as_bytes() or .as_str())",
                self.prog.modules[self.cur_mod].file.path, line, expected, actual
            ));
        }
        Ok(())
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
        if let Ty::Option(inner) = to {
            if !matches!(from, Ty::Option(_)) {
                return self.option_some(&expr_c, inner);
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
        self.emit_block_ex(blk, expected, false, Vec::new())
    }

    fn emit_block_ex(
        &mut self,
        blk: &Block,
        expected: Option<&Ty>,
        is_loop: bool,
        pre_cleanups: Vec<String>,
    ) -> Result<(String, Option<String>, Ty), String> {
        self.scopes.push(HashMap::new());
        self.cleanup_scopes.push(CleanupScope {
            cleanups: pre_cleanups,
            is_loop,
        });
        let mut code = String::new();
        for stmt in &blk.stmts {
            code.push_str(&self.emit_stmt(stmt)?);
        }
        let (tail_c, tail_ty, moved_c) = if let Some(tail) = &blk.tail {
            let (pre, e, t) = if is_loop { self.emit_expr(tail, expected)? } else { self.emit_owned_expr(tail, expected)? };
            if !is_loop { self.check_string_escape(tail, self.scopes.len() == 2)?; }
            code.push_str(&pre);
            let mv = if !is_loop && t != Ty::Unit {
                self.mark_moved_any(tail)
            } else {
                String::new()
            };
            (Some(e), t, mv)
        } else {
            (None, Ty::Unit, String::new())
        };
        let cs = self.cleanup_scopes.pop().unwrap();
        self.scopes.pop();

        if cs.cleanups.is_empty() {
            if !moved_c.is_empty() {
                code.push_str(&moved_c);
            }
            return Ok((code, tail_c, tail_ty));
        }

        let mut cleanup_c = String::new();
        for c in cs.cleanups.iter().rev() {
            cleanup_c.push_str(c);
        }
        if let Some(tc) = tail_c {
            if tail_ty == Ty::Unit || tc == "0" || tc.is_empty() {
                if !tc.is_empty() && tc != "0" {
                    code.push_str(&format!("(void)({});\n", tc));
                }
                code.push_str(&cleanup_c);
                Ok((code, None, Ty::Unit))
            } else {
                let val_ty = if tail_ty == Ty::Unknown {
                    expected.cloned().unwrap_or(Ty::Int)
                } else {
                    tail_ty.clone()
                };
                let ct = self.c_type(&val_ty);
                let tmp = format!("__blk_{}", self.next_tmp());
                code.push_str(&format!("{} {} = {};\n", ct, tmp, tc));
                if !moved_c.is_empty() {
                    code.push_str(&moved_c);
                }
                code.push_str(&self.protect_result(&val_ty, &tmp, cleanup_c));
                Ok((code, Some(tmp), val_ty))
            }
        } else {
            code.push_str(&cleanup_c);
            Ok((code, None, Ty::Unit))
        }
    }

    fn emit_stmt(&mut self, stmt: &Stmt) -> Result<String, String> {
        match stmt {
            Stmt::Let {
                name,
                is_mut,
                ty,
                value,
                line,
            } => {
                let hint = ty.as_ref().map(|t| self.resolve_type(self.cur_mod, t));
                let (pre, val_c, val_ty) = self.emit_expr(value, hint.as_ref())?;
                let borrowed = self.borrow_affine_projection(value, &val_ty);
                let (pre, val_c, val_ty) = if borrowed { (pre, val_c, val_ty) }
                    else { self.take_expression(value, pre, val_c, val_ty)? };
                if let Some(ref h) = hint {
                    self.check_nominal_compat(h, &val_ty, *line)?;
                }
                let moved_c = self.mark_moved_any(value);
                let final_ty = hint.unwrap_or(val_ty.clone());
                self.check_wrapper(&final_ty)?;
                let final_val = self.coerce_ret(val_c, &val_ty, &final_ty);
                let ct = self.c_type(&final_ty);
                let cname = format!("v_{}_{}", sanitize_c_ident(name), self.next_tmp());
                let mut drop_decl = String::new();
                let (binding, drop_skip) = if borrowed { (cname.clone(), String::new()) }
                    else { self.bind_local(&cname, &final_ty, &mut drop_decl) };
                if self.readonly_receiver(value) { self.readonly_bindings.insert(binding.clone()); }
                if !*is_mut && matches!(final_ty, Ty::Fn(..)) && self.worker_callback(value) {
                    self.worker_callbacks.insert(binding.clone());
                }
                let sources = self.string_loan_sources(value);
                if !sources.is_empty() { self.string_loans.insert(binding.clone(), sources); }
                self.scopes.last_mut().unwrap().insert(
                    name.clone(),
                    LocalVar {
                        c_name: binding,
                        ty: final_ty,
                        is_mut: *is_mut,
                        is_ptr: false,
                        drop_skip_var: drop_skip,
                    },
                );
                Ok(format!("{}{} {} = {};\n{}{}", pre, ct, cname, final_val, moved_c, drop_decl))
            }
            Stmt::LetTuple { names, value, .. } => {
                let (pre, val_c, val_ty) = self.emit_owned_expr(value, None)?;
                let moved_c = self.mark_moved_any(value);
                let ct = self.c_type(&val_ty);
                let tv = format!("__tup_{}", self.next_tmp());
                let mut out = format!("{}{} {} = {};\n{}", pre, ct, tv, val_c, moved_c);
                let elem_tys: Vec<Ty> = match &val_ty {
                    Ty::Tuple(es) => es.clone(),
                    _ => vec![],
                };
                let loans = self.string_loan_sources(value);
                for (idx, name) in names.iter().enumerate() {
                    let ety = elem_tys.get(idx).cloned().unwrap_or(Ty::Int);
                    if name == "_" {
                        out.push_str(&self.ownership_code(&format!("{}.f{}", tv, idx), &ety, "drop"));
                        continue;
                    }
                    let ect = self.c_type(&ety);
                    let cname = format!("v_{}_{}", sanitize_c_ident(name), self.next_tmp());
                    if !loans.is_empty() && self.type_carries_string(&ety, &mut HashSet::new()) {
                        self.string_loans.insert(cname.clone(), loans.clone());
                    }
                    out.push_str(&format!("{} {} = {}.f{};\n", ect, cname, tv, idx));
                    let (cname, drop_skip) = self.bind_local(&cname, &ety, &mut out);
                    self.scopes.last_mut().unwrap().insert(
                        name.clone(),
                        LocalVar {
                            c_name: cname,
                            ty: ety,
                            is_mut: false,
                            is_ptr: false,
                            drop_skip_var: drop_skip,
                        },
                    );
                }
                Ok(out)
            }
            Stmt::Assign {
                target, op, value, ..
            } => {
                self.check_writable(target)?;
                if let Expr::Field { obj, field, .. } = target {
                    let (po, oc, ot) = self.emit_expr(obj, None)?;
                    if matches!(ot, Ty::Protected(Protection::Frozen | Protection::RwReadGuard, _)) {
                        return Err("cannot mutate a read-only projection".into());
                    }
                    let is_guard = matches!(ot, Ty::Protected(k, _) if k.guard());
                    let (po, oc, ot) = self.project_protected(po, oc, ot);
                    let mut fty = Ty::Unknown;
                    let mut c_field = field.clone();
                    let mut is_ptr_obj = false;
                    let mut is_heap_obj = is_guard || self.heap_place(obj);
                    let mut dynamic_heap = !is_heap_obj && self.heap_receiver && Self::place_root(obj) == Some("self");
                    match &ot {
                        Ty::Shared(inner) | Ty::Own(inner) | Ty::Boxed(inner) => {
                            is_ptr_obj = true;
                            is_heap_obj |= matches!(&ot, Ty::Shared(_) | Ty::Own(_));
                            if is_heap_obj { dynamic_heap = false; }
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
                        Ty::Tuple(elems) => {
                            if let Ok(i) = field.parse::<usize>() {
                                if let Some(ty) = elems.get(i) {
                                    fty = ty.clone();
                                    c_field = format!("f{}", i);
                                }
                            }
                        }
                        _ => {}
                    }
                    if *op != AssignOp::Set && matches!(fty, Ty::Opaque(_)) {
                        return Err(format!("compound assignment is not supported on {:?}", fty));
                    }
                    let (pre_v, v_c, v_ty) = self.emit_owned_expr(value, Some(&fty))?;
                    let v_coerced = self.coerce_ret(v_c, &v_ty, &fty);
                    if *op == AssignOp::Set && !is_heap_obj && !dynamic_heap { self.bind_string_loan(target, value)?; }
                    if is_heap_obj && !is_ptr_obj && matches!(fty, Ty::Str | Ty::Bytes) {
                        let acc = format!("({}).{}", oc, c_field);
                        let rhs = if *op == AssignOp::Add { format!("keel_str_concat({}, {})", acc, v_coerced) } else { v_coerced };
                        return Ok(format!("{}{}keel_str_replace_persist(&{}, {});\n", po, pre_v, acc, rhs));
                    }
                    if is_heap_obj && matches!(fty, Ty::Str | Ty::Bytes) {
                        let shv = format!("__shs_{}", self.next_tmp());
                        let ct = self.c_type(&ot);
                        if *op == AssignOp::Add {
                            return Ok(format!(
                                "{}{}{} {} = {};\nkeel_str_replace_persist(&({}->{}), keel_str_concat({}->{}, {}));\n",
                                po, pre_v, ct, shv, oc, shv, c_field, shv, c_field, v_coerced
                            ));
                        }
                        return Ok(format!(
                            "{}{}{} {} = {};\nkeel_str_replace_persist(&({}->{}), {});\n",
                            po, pre_v, ct, shv, oc, shv, c_field, v_coerced
                        ));
                    }
                    let acc = if is_ptr_obj {
                        format!("({})->{}", oc, c_field)
                    } else {
                        format!("({}).{}", oc, c_field)
                    };
                    if dynamic_heap && matches!(fty, Ty::Str | Ty::Bytes) && matches!(op, AssignOp::Set | AssignOp::Add) {
                        let rhs = if *op == AssignOp::Add { format!("keel_str_concat({}, {})", acc, v_coerced) } else { v_coerced };
                        return Ok(format!("{}{}if (__heap_self) {{ keel_str_replace_persist(&{}, {}); }} else {{ {} = {}; }}\n", po, pre_v, acc, rhs, acc, rhs));
                    }
                    if *op == AssignOp::Set && (is_heap_obj || dynamic_heap || self.has_ownership(&fty)) {
                        let ct = self.c_type(&fty);
                        let tmp = format!("__asgn_{}", self.next_tmp());
                        let slot = format!("__slot_{}", self.next_tmp());
                        let mut persist = if is_heap_obj || dynamic_heap { self.ownership_code(&tmp, &fty, "persist") } else { String::new() };
                        let place = format!("(*{})", slot);
                        let mut drop = self.ownership_code(&place, &fty, if is_heap_obj { "heap_drop" } else { "drop" });
                        if dynamic_heap {
                            if !persist.is_empty() { persist = format!("if (__heap_self) {{\n{}}}\n", persist); }
                            let heap_drop = self.ownership_code(&place, &fty, "heap_drop");
                            if heap_drop != drop { drop = format!("if (__heap_self) {{\n{}}} else {{\n{}}}\n", heap_drop, drop); }
                        }
                        if !persist.is_empty() || !drop.is_empty() {
                            return Ok(format!("{}{}{} {} = {};\n{}{} *{} = &{};\n{}*{} = {};\n", po, pre_v, ct, tmp, v_coerced, persist, ct, slot, acc, drop, slot, tmp));
                        }
                    }
                    if fty == Ty::Str && *op == AssignOp::Add {
                        return Ok(format!(
                            "{}{}{} = keel_str_concat({}, {});\n",
                            po, pre_v, acc, acc, v_coerced
                        ));
                    }
                    if *op == AssignOp::Div {
                        let eff_t = match &fty {
                            Ty::Newtype(cn) => self.newtype_base(cn),
                            other => other.clone(),
                        };
                        let ct = self.c_type(&fty);
                        let id = self.next_tmp();
                        if eff_t == Ty::Int {
                            return Ok(format!(
                                "{}{}{{ int64_t __rhs_{} = (int64_t)({}); void *__ptr_{} = (void *)&({}); {} __cur_{}; memcpy(&__cur_{}, __ptr_{}, sizeof(__cur_{})); __cur_{} = keel_div_i64(__cur_{}, __rhs_{}); memcpy(__ptr_{}, &__cur_{}, sizeof(__cur_{})); }}\n",
                                po, pre_v, id, v_coerced, id, acc, ct, id, id, id, id, id, id, id, id, id, id
                            ));
                        }
                        if eff_t == Ty::U128 {
                            return Ok(format!(
                                "{}{}{{ KeelU128 __rhs_{} = ({}); void *__ptr_{} = (void *)&({}); KeelU128 __cur_{}; memcpy(&__cur_{}, __ptr_{}, sizeof(__cur_{})); __cur_{} = keel_u128_div(__cur_{}, __rhs_{}); memcpy(__ptr_{}, &__cur_{}, sizeof(__cur_{})); }}\n",
                                po, pre_v, id, v_coerced, id, acc, id, id, id, id, id, id, id, id, id, id
                            ));
                        }
                        if matches!(eff_t, Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64) {
                            return Ok(format!(
                                "{}{}{{ uint64_t __rhs_{} = (uint64_t)({}); void *__ptr_{} = (void *)&({}); {} __cur_{}; memcpy(&__cur_{}, __ptr_{}, sizeof(__cur_{})); __cur_{} = ({})keel_div_u64((uint64_t)__cur_{}, __rhs_{}); memcpy(__ptr_{}, &__cur_{}, sizeof(__cur_{})); }}\n",
                                po, pre_v, id, v_coerced, id, acc, ct, id, id, id, id, id, ct, id, id, id, id, id
                            ));
                        }
                    }
                    if *op != AssignOp::Set && *op != AssignOp::Div && fty == Ty::U16 {
                        let bop = match op {
                            AssignOp::Add => "+",
                            AssignOp::Sub => "-",
                            AssignOp::Mul => "*",
                            _ => "+",
                        };
                        let id = self.next_tmp();
                        return Ok(format!(
                            "{}{}{{ uint32_t __rhs_{} = (uint32_t)({}); void *__ptr_{} = (void *)&({}); uint16_t __cur_{}; memcpy(&__cur_{}, __ptr_{}, sizeof(__cur_{})); __cur_{} = (uint16_t)(((uint32_t)__cur_{}) {} __rhs_{}); memcpy(__ptr_{}, &__cur_{}, sizeof(__cur_{})); }}\n",
                            po, pre_v, id, v_coerced, id, acc, id, id, id, id, id, id, bop, id, id, id, id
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
                if let Expr::Index { obj, idx, .. } = target {
                    let (po, oc, ot) = self.emit_expr(obj, None)?;
                    if matches!(ot, Ty::Protected(Protection::Frozen | Protection::RwReadGuard, _)) {
                        return Err("cannot mutate a read-only projection".into());
                    }
                    let (po, oc, ot) = self.project_protected(po, oc, ot);
                    let (pi, ic, _) = self.emit_expr(idx, Some(&Ty::Int))?;
                    if let Ty::List(elem_t) = ot {
                        if *op != AssignOp::Set && matches!(*elem_t, Ty::Opaque(_)) {
                            return Err(format!("compound assignment is not supported on {:?}", elem_t));
                        }
                        let (pre_v, v_c, v_ty) = self.emit_owned_expr(value, Some(&elem_t))?;
                        let v_coerced = self.coerce_ret(v_c, &v_ty, &elem_t);
                        if *op == AssignOp::Set { self.bind_string_loan(target, value)?; }
                        let ect = self.c_type(&elem_t);
                        let tmp = format!("__lv_{}", self.next_tmp());
                        if *op == AssignOp::Set {
                            return Ok(format!(
                                "{}{}{}{} {} = {}; keel_list_set_sized(&{}, {}, &{}, (int32_t)sizeof({}));\n",
                                po, pi, pre_v, ect, tmp, v_coerced, oc, ic, tmp, ect
                            ));
                        }
                        let ov = format!("__lo_{}", self.next_tmp());
                        let iv = format!("__li_{}", self.next_tmp());
                        let cur_expr = format!(
                            "(*({} *)keel_list_get_ptr_sized((*{}), {}, (int32_t)sizeof({})))",
                            ect, ov, iv, ect
                        );
                        let rhs = if *elem_t == Ty::Str && *op == AssignOp::Add {
                            format!("keel_str_concat({}, {})", cur_expr, v_coerced)
                        } else if *op == AssignOp::Div {
                            let eff_e = match elem_t.as_ref() {
                                Ty::Newtype(cn) => self.newtype_base(cn),
                                other => other.clone(),
                            };
                            if eff_e == Ty::Int {
                                format!("keel_div_i64((int64_t)({}), (int64_t)({}))", cur_expr, v_coerced)
                            } else if eff_e == Ty::U128 {
                                format!("keel_u128_div(({}), ({}))", cur_expr, v_coerced)
                            } else if matches!(eff_e, Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64) {
                                format!("({})keel_div_u64((uint64_t)({}), (uint64_t)({}))", ect, cur_expr, v_coerced)
                            } else {
                                format!("(({}) / ({}))", cur_expr, v_coerced)
                            }
                        } else {
                            let op_s = match op {
                                AssignOp::Add => "+",
                                AssignOp::Sub => "-",
                                AssignOp::Mul => "*",
                                AssignOp::Div => "/",
                                AssignOp::Set => "=",
                            };
                            if *elem_t == Ty::U16 {
                                format!("((uint16_t)(((uint32_t)({})) {} ((uint32_t)({}))))", cur_expr, op_s, v_coerced)
                            } else {
                                format!("(({}) {} ({}))", cur_expr, op_s, v_coerced)
                            }
                        };
                        return Ok(format!(
                            "{}KeelList *{} = &({});\n{}int64_t {} = {};\n{}{} {} = {};\nkeel_list_set_sized({}, {}, &{}, (int32_t)sizeof({}));\n",
                            po, ov, oc, pi, iv, ic, pre_v, ect, tmp, rhs, ov, iv, tmp, ect
                        ));
                    }
                    if let Ty::Vec(elem_t) = ot {
                        self.check_heap_element(&elem_t)?;
                        if *op != AssignOp::Set && matches!(*elem_t, Ty::Opaque(_)) {
                            return Err(format!("compound assignment is not supported on {:?}", elem_t));
                        }
                        let (mut pre_v, v_c, v_ty) = self.emit_owned_expr(value, Some(&elem_t))?;
                        let v_coerced = self.coerce_ret(v_c, &v_ty, &elem_t);
                        if matches!(elem_t.as_ref(), Ty::Str | Ty::Bytes) {
                            if *op == AssignOp::Set {
                                return Ok(format!(
                                    "{}{}{}keel_strvec_set({}, {}, {});\n",
                                    po, pi, pre_v, oc, ic, v_coerced
                                ));
                            }
                            let ov = format!("__svo_{}", self.next_tmp());
                            let iv = format!("__svi_{}", self.next_tmp());
                            return Ok(format!(
                                "{}int64_t {} = {};\n{}int64_t {} = {};\n{}keel_strvec_set({}, {}, keel_str_concat(keel_strvec_get({}, {}), {}));\n",
                                po, ov, oc, pi, iv, ic, pre_v, ov, iv, ov, iv, v_coerced
                            ));
                        }
                        if *op == AssignOp::Set {
                            let packed = self.heap_element_pack(&mut pre_v, &v_coerced, &elem_t);
                            return Ok(format!(
                                "{}{}{}keel_intvec_set({}, {}, {});\n",
                                po, pi, pre_v, oc, ic, packed
                            ));
                        }
                        let ov = format!("__svo_{}", self.next_tmp());
                        let iv = format!("__svi_{}", self.next_tmp());
                        let raw = format!("keel_intvec_get({}, {})", ov, iv);
                        let cur_expr = self.heap_element_unpack(&raw, &elem_t);
                        let ect = self.c_type(&elem_t);
                        let next_expr = if *op == AssignOp::Div {
                            let eff_e = match elem_t.as_ref() {
                                Ty::Newtype(cn) => self.newtype_base(cn),
                                other => other.clone(),
                            };
                            if eff_e == Ty::Int {
                                format!("keel_div_i64((int64_t)({}), (int64_t)({}))", cur_expr, v_coerced)
                            } else if eff_e == Ty::U128 {
                                format!("keel_u128_div(({}), ({}))", cur_expr, v_coerced)
                            } else if matches!(eff_e, Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64) {
                                format!("({})keel_div_u64((uint64_t)({}), (uint64_t)({}))", ect, cur_expr, v_coerced)
                            } else {
                                format!("(({}) / ({}))", cur_expr, v_coerced)
                            }
                        } else {
                            let op_s = match op {
                                AssignOp::Add => "+",
                                AssignOp::Sub => "-",
                                AssignOp::Mul => "*",
                                AssignOp::Div => "/",
                                AssignOp::Set => "=",
                            };
                            if *elem_t == Ty::U16 {
                                format!("((uint16_t)(((uint32_t)({})) {} ((uint32_t)({}))))", cur_expr, op_s, v_coerced)
                            } else {
                                format!("(({}) {} ({}))", cur_expr, op_s, v_coerced)
                            }
                        };
                        let nv = format!("__svv_{}", self.next_tmp());
                        let mut pack_pre = String::new();
                        let packed = self.heap_element_pack(&mut pack_pre, &nv, &elem_t);
                        return Ok(format!(
                            "{}int64_t {} = {};\n{}int64_t {} = {};\n{}{} {} = {};\n{}keel_intvec_set({}, {}, {});\n",
                            po, ov, oc, pi, iv, ic, pre_v, ect, nv, next_expr, pack_pre, ov, iv, packed
                        ));
                    }
                }
                let rebound = if *op == AssignOp::Set {
                    if let Expr::Ident(name, _) = target { self.lookup_var(name) } else { None }
                } else { None };
                let moved_target = rebound.as_ref().map(|lv| self.moved.remove(&lv.c_name)).unwrap_or(false);
                let (pre_t, t_c, t_ty) = self.emit_expr(target, None)?;
                if moved_target { self.moved.insert(rebound.as_ref().unwrap().c_name.clone()); }
                if *op != AssignOp::Set && matches!(t_ty, Ty::Opaque(_)) {
                    return Err(format!("compound assignment is not supported on {:?}", t_ty));
                }
                let (pre_v, v_c, v_ty) = self.emit_owned_expr(value, Some(&t_ty))?;
                let v_coerced = self.coerce_ret(v_c, &v_ty, &t_ty);
                if *op == AssignOp::Set { self.bind_string_loan(target, value)?; }
                if matches!(t_ty, Ty::Str | Ty::Bytes) && matches!(op, AssignOp::Set | AssignOp::Add) {
                    let flag = self.persisted_place(target);
                    if flag != "false" {
                        let rhs = if *op == AssignOp::Add { format!("keel_str_concat({}, {})", t_c, v_coerced) } else { v_coerced };
                        return Ok(format!("{}{}if ({}) {{ keel_str_replace_persist(&{}, {}); }} else {{ {} = {}; }}\n", pre_t, pre_v, flag, t_c, rhs, t_c, rhs));
                    }
                }
                if *op == AssignOp::Set && self.has_ownership(&t_ty) {
                    let mut bind = String::new();
                    let mut live = "true".to_string();
                    if let Some(lv) = rebound {
                        if self.ownership_kinds(&t_ty).1 && !lv.is_ptr && lv.drop_skip_var != "managed" {
                            return Err("cannot replace borrowed affine value".to_string());
                        }
                        if let Some(slot) = self.cleanup_slots.get(&lv.c_name) {
                            live = format!("!{}->moved", slot);
                            bind = format!("{}->moved = false;\n", slot);
                        }
                        self.moved.remove(&lv.c_name);
                    }
                    let ct = self.c_type(&t_ty);
                    let tmp = format!("__asgn_{}", self.next_tmp());
                    let drop = self.ownership_code("__old", &t_ty, "drop");
                    return Ok(format!("{pre_t}{pre_v}{ct} {tmp} = {v_coerced};\n{{ {ct} __old = {t_c}; bool __live = {live}; {t_c} = {tmp}; {bind}if (__live) {{ {drop} }} }}\n"));
                }
                if *op == AssignOp::Set {
                    if let Expr::Ident(name, _) = target {
                        if let Some(lv) = self.lookup_var(name) {
                            if !lv.drop_skip_var.is_empty() {
                                if let Ty::Struct(ref scn) = t_ty {
                                    if let Some(dsig) = self.methods.get(&(scn.clone(), "drop".to_string())).cloned() {
                                        let moved_c = self.mark_moved_any(value);
                                        let ct = self.c_type(&t_ty);
                                        let tmp = format!("__asgn_{}", self.next_tmp());
                                        let drop_call = format!("if (!{}) {}", lv.drop_skip_var, Self::drop_call(&dsig, &lv.c_name, false));
                                        return Ok(format!(
                                            "{}{}{} {} = {};\n{}{}{} = {};\n{} = false;\n",
                                            pre_t, pre_v, ct, tmp, v_coerced, moved_c, drop_call, t_c, tmp, lv.drop_skip_var
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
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
                if *op == AssignOp::Div {
                    let eff_t = match &t_ty {
                        Ty::Newtype(cn) => self.newtype_base(cn),
                        other => other.clone(),
                    };
                    let ct = self.c_type(&t_ty);
                    let id = self.next_tmp();
                    if eff_t == Ty::Int {
                        return Ok(format!(
                            "{}{}{}{{ int64_t __rhs_{} = (int64_t)({}); {} *__ptr_{} = &({}); *__ptr_{} = keel_div_i64(*__ptr_{}, __rhs_{}); }}\n",
                            pre_t, pre_v, "", id, v_coerced, ct, id, t_c, id, id, id
                        ));
                    }
                    if eff_t == Ty::U128 {
                        return Ok(format!(
                            "{}{}{{ KeelU128 __rhs_{} = ({}); KeelU128 *__ptr_{} = &({}); *__ptr_{} = keel_u128_div(*__ptr_{}, __rhs_{}); }}\n",
                            pre_t, pre_v, id, v_coerced, id, t_c, id, id, id
                        ));
                    }
                    if matches!(eff_t, Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64) {
                        return Ok(format!(
                            "{}{}{{ uint64_t __rhs_{} = (uint64_t)({}); {} *__ptr_{} = &({}); *__ptr_{} = ({})keel_div_u64((uint64_t)(*__ptr_{}), __rhs_{}); }}\n",
                            pre_t, pre_v, id, v_coerced, ct, id, t_c, id, ct, id, id
                        ));
                    }
                }
                if *op != AssignOp::Set && *op != AssignOp::Div && t_ty == Ty::U16 {
                    let bop = match op {
                        AssignOp::Add => "+",
                        AssignOp::Sub => "-",
                        AssignOp::Mul => "*",
                        _ => "+",
                    };
                    let id = self.next_tmp();
                    return Ok(format!(
                        "{}{}{{ uint32_t __rhs_{} = (uint32_t)({}); uint16_t *__ptr_{} = &({}); *__ptr_{} = (uint16_t)(((uint32_t)(*__ptr_{})) {} __rhs_{}); }}\n",
                        pre_t, pre_v, id, v_coerced, id, t_c, id, id, bop, id
                    ));
                }
                Ok(format!("{}{}{} {} {};\n", pre_t, pre_v, t_c, op_s, v_coerced))
            }
            Stmt::Expr(e) => {
                let (pre, ec, ty) = self.emit_expr(e, None)?;
                if self.has_ownership(&ty) && !self.expr_is_borrow(e) {
                    let ct = self.c_type(&ty);
                    let tmp = format!("__discard_{}", self.next_tmp());
                    let drop = self.ownership_code(&tmp, &ty, "drop");
                    return Ok(format!("{}{} {} = {};\n{}", pre, ct, tmp, ec, drop));
                }
                if ec.is_empty() || ec == "0" {
                    Ok(pre)
                } else {
                    Ok(format!("{}(void)({});\n", pre, ec))
                }
            }
            Stmt::Return(opt_e, _) => {
                let cleanups = self.emit_all_cleanups();
                let fn_ret = self.cur_fn_ret.clone();
                let rc = self.c_type(&fn_ret);
                if let Some(e) = opt_e {
                    let (pre, ec, et) = self.emit_owned_expr(e, Some(&fn_ret))?;
                    self.check_string_escape(e, true)?;
                    let final_v = self.coerce_ret(ec, &et, &fn_ret);
                    let moved_c = self.mark_moved_any(e);
                    if !cleanups.is_empty() {
                        let rv = format!("__rv_{}", self.next_tmp());
                        Ok(format!(
                            "{}{} {} = {};\n{}{}return {};\n",
                            pre, rc, rv, final_v, moved_c, self.protect_result(&fn_ret, &rv, cleanups), rv
                        ))
                    } else {
                        Ok(format!("{}{}return {};\n", pre, moved_c, final_v))
                    }
                } else if self.cur_fn_fallible && matches!(&fn_ret, Ty::Result(inner) if **inner == Ty::Unit) {
                    Ok(format!(
                        "{}return ({}){{ .is_ok = true, .ok = 0 }};\n",
                        cleanups, rc
                    ))
                } else if contains_opaque(&fn_ret) {
                    Err(format!("bare return cannot return {:?}", fn_ret))
                } else {
                    Ok(format!("{}return 0;\n", cleanups))
                }
            }
            Stmt::Break(_) => {
                let cleanups = self.emit_loop_cleanups();
                Ok(format!("{}break;\n", cleanups))
            }
            Stmt::Continue(_) => {
                let cleanups = self.emit_loop_cleanups();
                Ok(format!("{}continue;\n", cleanups))
            }
            Stmt::While { cond, body, .. } => {
                let (pc, cc, _) = self.emit_expr(cond, Some(&Ty::Bool))?;
                let (mut bc, btail, _) = self.emit_block_ex(body, None, true, Vec::new())?;
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                if pc.is_empty() {
                    Ok(format!("while ({}) {{\n{}}}\n", cc, bc))
                } else {
                    Ok(format!("for (;;) {{\n{}if (!({})) break;\n{}}}\n", pc, cc, bc))
                }
            }
            Stmt::WhileLet {
                pat,
                scrutinee,
                body,
                ..
            } => {
                let (ps, sc, st, borrowed) = self.emit_pattern_scrutinee(scrutinee)?;
                let sct = self.c_type(&st);
                let sv = format!("__wls_{}", self.next_tmp());
                let mut pre = format!("{ps}{sct} {sv} = {sc};\n");
                let (sv, drop) = self.bind_scrutinee(sv, &st, borrowed, &mut pre);
                self.scopes.push(HashMap::new());
                let (cond, bind_code, cleanups) = self.emit_owned_pattern(&sv, &st, pat, &drop)?;
                self.bind_pattern_string_loans(scrutinee);
                let (mut bc, btail, _) = self.emit_block_ex(body, None, true, cleanups)?;
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                self.scopes.pop();
                Ok(format!(
                    "for (;;) {{\n{pre}if (!({cond})) {{ {drop}break; }}\n{bind_code}{bc}}}\n"
                ))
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
                        drop_skip_var: String::new(),
                    },
                );
                let (mut bc, btail, _) = self.emit_block_ex(body, None, true, Vec::new())?;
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
                var,
                tuple_vars,
                iter,
                body,
                ..
            } => {
                let (pi, ic, it) = self.emit_expr(iter, None)?;
                let (pi, ic, cleanup) = self.stage_protected(iter, pi, ic, &it);
                let protected = matches!(it, Ty::Protected(k, _) if k.projects()) || self.protected_origin(iter);
                let (pi, ic, it) = self.project_protected(pi, ic, it);
                let elem_ty = match &it {
                    Ty::List(e) | Ty::Vec(e) => (**e).clone(),
                    Ty::Str | Ty::Bytes => Ty::Byte,
                    _ => Ty::Int,
                };
                let ect = self.c_type(&elem_ty);
                let lv = format!("__lst_{}", self.next_tmp());
                let idxv = format!("__idx_{}", self.next_tmp());
                let iv = if !tuple_vars.is_empty() {
                    format!("__ftup_{}", self.next_tmp())
                } else {
                    format!("v_{}_{}", sanitize_c_ident(var), self.next_tmp())
                };
                self.scopes.push(HashMap::new());
                let mut tuple_bind_c = String::new();
                if !tuple_vars.is_empty() {
                    let elem_tys: Vec<Ty> = match &elem_ty {
                        Ty::Tuple(es) => es.clone(),
                        _ => vec![],
                    };
                    for (idx, tname) in tuple_vars.iter().enumerate() {
                        if tname == "_" {
                            continue;
                        }
                        let sub_ty = elem_tys.get(idx).cloned().unwrap_or(Ty::Int);
                        let sub_ct = self.c_type(&sub_ty);
                        let sub_c = format!("v_{}_{}", sanitize_c_ident(tname), self.next_tmp());
                        tuple_bind_c.push_str(&format!("{} {} = {}.f{};\n", sub_ct, sub_c, iv, idx));
                        self.scopes.last_mut().unwrap().insert(
                            tname.clone(),
                            LocalVar {
                                c_name: sub_c,
                                ty: sub_ty,
                                is_mut: false,
                                is_ptr: false,
                                drop_skip_var: String::new(),
                            },
                        );
                    }
                } else {
                    self.scopes.last_mut().unwrap().insert(
                        var.clone(),
                        LocalVar {
                            c_name: iv.clone(),
                            ty: elem_ty.clone(),
                            is_mut: false,
                            is_ptr: false,
                            drop_skip_var: String::new(),
                        },
                    );
                }
                let mut item_cleanups = Vec::new();
                if protected && !self.ownership_kinds(&elem_ty).1 {
                    let copy = self.snapshot_code(&iv, &elem_ty, "thaw");
                    let drop = self.ownership_code(&iv, &elem_ty, "drop");
                    tuple_bind_c = format!("{}{}", copy, tuple_bind_c);
                    if !drop.is_empty() { item_cleanups.push(drop); }
                }
                self.cleanup_scopes.push(CleanupScope { cleanups: vec![cleanup.clone()], is_loop: false });
                let (mut bc, btail, _) = self.emit_block_ex(body, None, true, item_cleanups)?;
                self.cleanup_scopes.pop();
                if let Some(t) = btail {
                    if !t.is_empty() && t != "0" { bc.push_str(&format!("(void)({});\n", t)); }
                }
                self.scopes.pop();
                let code = (|| -> Result<String, String> { if matches!(it, Ty::Str | Ty::Bytes) {
                    Ok(format!(
                        "{}KeelStr {} = {};\nfor (int64_t {} = 0; {} < {}.len; {}++) {{\nuint8_t {} = (uint8_t){}.ptr[{}];\n{}{}}}\n",
                        pi, lv, ic, idxv, idxv, lv, idxv, iv, lv, idxv, tuple_bind_c, bc
                    ))
                } else if matches!(it, Ty::Vec(_)) {
                    let lenv = format!("__len_{}", self.next_tmp());
                    if elem_ty == Ty::Str || elem_ty == Ty::Bytes {
                        Ok(format!(
                            "{}int64_t {} = {};\nint64_t {} = keel_strvec_len({});\nfor (int64_t {} = 0; {} < {}; {}++) {{\nKeelStr {} = keel_strvec_get({}, {});\n{}{}}}\n",
                            pi, lv, ic, lenv, lv, idxv, idxv, lenv, idxv, iv, lv, idxv, tuple_bind_c, bc
                        ))
                    } else {
                        let raw = format!("keel_intvec_get({}, {})", lv, idxv);
                        let unpacked = self.heap_element_unpack(&raw, &elem_ty);
                        Ok(format!(
                            "{}int64_t {} = {};\nint64_t {} = keel_intvec_len({});\nfor (int64_t {} = 0; {} < {}; {}++) {{\n{} {} = {};\n{}{}}}\n",
                            pi, lv, ic, lenv, lv, idxv, idxv, lenv, idxv, ect, iv, unpacked, tuple_bind_c, bc
                        ))
                    }
                } else {
                    Ok(format!(
                        "{}KeelList {} = {};\nfor (int64_t {} = 0; {} < keel_list_len({}); {}++) {{\n{} {} = *({} *)keel_list_get_ptr_sized({}, {}, (int32_t)sizeof({}));\n{}{}}}\n",
                        pi, lv, ic, idxv, idxv, lv, idxv, ect, iv, ect, lv, idxv, ect, tuple_bind_c, bc
                    ))
                } })()?;
                Ok(format!("{}{}", code, cleanup))
            }
            Stmt::Defer { body, .. } => {
                let signature = Ty::Fn(Vec::new(), Box::new(Ty::Unit));
                let (pre, slot, _) = self.emit_lambda(&[], body, Some(&signature), true)?;
                self.cleanup_scopes.last_mut().unwrap().cleanups.push(format!("keel_cleanup_run_slot({slot});\n"));
                Ok(pre)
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
        let addr = expr as *const Expr as usize;
        self.string_loan_exprs.remove(&addr);
        self.owned_projections.remove(&addr);
        self.packed_field_exprs.remove(&addr);
        self.unaddressable_index_exprs.remove(&addr);
        let result = self.emit_expr_inner(expr, expected)?;
        if let Expr::Call { callee, .. } = expr {
            if let Expr::Field { obj, field, .. } = callee.as_ref() {
                if self.protected_origin(obj) && matches!(field.as_str(), "get" | "get_or" | "get_copy") &&
                    !self.ownership_kinds(&result.2).1 {
                    self.owned_projections.insert(addr);
                }
            }
        }
        let tracks_guard = !matches!(result.2, Ty::Int | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Byte | Ty::Bool | Ty::Float | Ty::Unit |
            Ty::Shared(_) | Ty::Weak(_) | Ty::Protected(Protection::Frozen, _));
        let mut sources = if tracks_guard || self.type_carries_string(&result.2, &mut HashSet::new()) {
            self.string_loan_sources(expr)
        } else { HashSet::new() };
        if tracks_guard {
            if Self::guard_resource(&result.2) {
                if let Expr::Call { callee, .. } = expr {
                    if let Expr::Field { obj, .. } = callee.as_ref() { sources.extend(self.string_loan_sources(obj)); }
                }
            }
            let projection = match expr {
                Expr::Field { obj, .. } | Expr::Index { obj, .. } => Some(obj.as_ref()),
                Expr::Call { callee, .. } => match callee.as_ref() {
                    Expr::Field { obj, field, .. } if matches!(field.as_str(), "get" | "lock" | "read" | "write") => Some(obj.as_ref()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(obj) = projection {
                if matches!(self.place_type(obj), Ty::Protected(_, _)) {
                    if let Some(v) = Self::place_root(obj).and_then(|n| self.lookup_var(n)) {
                        sources.insert(v.c_name);
                    }
                }
            }
        }
        self.string_loan_exprs.insert(addr, sources);
        if let Some(expected) = expected {
            if self.has_ownership(expected) || self.has_ownership(&result.2) || contains_opaque(expected) || contains_opaque(&result.2) {
                // Statement-position control flow does not coerce its discarded tail to Unit.
                if *expected != Ty::Unit || result.2 == Ty::Unit {
                    self.check_nominal_compat(expected, &result.2, 0)?;
                }
            }
        }
        Ok(result)
    }

    fn emit_expr_inner(&mut self, expr: &Expr, expected: Option<&Ty>) -> Result<(String, String, Ty), String> {
        match expr {
            Expr::Int(v) => Ok((String::new(), int_literal(*v), Ty::Int)),
            Expr::Float(v) => {
                let s = if v.fract() == 0.0 {
                    format!("{:.1}", v)
                } else {
                    format!("{}", v)
                };
                Ok((String::new(), s, Ty::Float))
            }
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
                    return Ok((String::new(), self.option_none(&opt_ty), opt_ty));
                }
                if let Some(lv) = self.lookup_var(name) {
                    if self.string_loans.get(&lv.c_name).is_some_and(|origins| origins.iter().any(|o| self.moved.contains(o))) {
                        return Err(format!("borrowed view '{}' used after its owner was moved or unlocked", name));
                    }
                    if self.moved.contains(&lv.c_name) {
                        return Err(format!("use of moved affine value '{}'", name));
                    }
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
                    return self.emit_fn_as_closure(&fn_cn);
                }
                Ok((String::new(), sanitize_c_ident(name), Ty::Unknown))
            }

            Expr::Unary { op, expr: inner, .. } => {
                let (pre, ec, et) = self.emit_expr(inner, expected)?;
                if matches!(et, Ty::Opaque(_)) {
                    return Err(format!("unary operator is not supported on {:?}", et));
                }
                match op {
                    UnaryOp::Neg => {
                        if et == Ty::U16 {
                            Ok((pre, format!("((uint16_t)(-((uint32_t)({}))))", ec), Ty::U16))
                        } else if et == Ty::Byte {
                            Ok((pre, format!("(-((int64_t)({})))", ec), Ty::Int))
                        } else {
                            Ok((pre, format!("(-({}))", ec), et))
                        }
                    }
                    UnaryOp::Not => Ok((pre, format!("(!({}))", ec), Ty::Bool)),
                }
            }

            Expr::Binary { op, left, right, line } => {
                let (pl, lc, lt) = self.emit_expr(left, None)?;
                let entry = if matches!(op, BinOp::And | BinOp::Or) { Some(self.moved.clone()) } else { None };
                let rhs_exp = if matches!(lt, Ty::Int | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Float) { None } else { Some(&lt) };
                let (pr, rc, rt) = self.emit_expr(right, rhs_exp)?;
                if let Some(entry) = entry { self.moved.extend(entry); }
                if !pr.is_empty() && matches!(op, BinOp::And | BinOp::Or) {
                    let result = format!("__short_{}", self.next_tmp());
                    let guard = if *op == BinOp::And { "" } else { "!" };
                    let pre = format!("{}bool {} = ({});\nif ({}{}) {{\n{}{} = ({});\n}}\n", pl, result, lc, guard, result, pr, result, rc);
                    return Ok((pre, result, Ty::Bool));
                }
                let pre = format!("{}{}", pl, pr);
                if matches!(lt, Ty::Opaque(_)) || matches!(rt, Ty::Opaque(_)) {
                    if lt == rt && matches!(op, BinOp::Eq | BinOp::Ne) {
                        let op = if *op == BinOp::Eq { "==" } else { "!=" };
                        return Ok((pre, format!("(({}) {} ({}))", lc, op, rc), Ty::Bool));
                    }
                    return Err(format!("operator requires compatible operands, got {:?} and {:?}", lt, rt));
                }
                // Enforce nominal type safety on binary ops
                if matches!(lt, Ty::Newtype(_)) || matches!(rt, Ty::Newtype(_)) {
                    if lt != rt {
                        return Err(format!(
                            "{}:{}: nominal type mismatch in binary op: {:?} vs {:?}",
                            self.prog.modules[self.cur_mod].file.path, line, lt, rt
                        ));
                    }
                }
                if (lt == Ty::Str && rt == Ty::Bytes) || (lt == Ty::Bytes && rt == Ty::Str) {
                    return Err(format!(
                        "{}:{}: cannot mix String and Bytes in binary op (use .as_bytes() or .as_str())",
                        self.prog.modules[self.cur_mod].file.path, line
                    ));
                }
                let eff_lt = match &lt {
                    Ty::Newtype(cn) => self.newtype_base(cn),
                    other => other.clone(),
                };
                let eff_rt = match &rt {
                    Ty::Newtype(cn) => self.newtype_base(cn),
                    other => other.clone(),
                };
                if (eff_lt == Ty::Str && eff_rt == Ty::Str) || (eff_lt == Ty::Bytes && eff_rt == Ty::Bytes) {
                    match op {
                        BinOp::Add => return Ok((pre, format!("keel_str_concat({}, {})", lc, rc), lt)),
                        BinOp::Eq => return Ok((pre, format!("keel_str_eq({}, {})", lc, rc), Ty::Bool)),
                        BinOp::Ne => return Ok((pre, format!("(!keel_str_eq({}, {}))", lc, rc), Ty::Bool)),
                        BinOp::Lt => return Ok((pre, format!("(keel_str_cmp({}, {}) < 0)", lc, rc), Ty::Bool)),
                        BinOp::Le => return Ok((pre, format!("(keel_str_cmp({}, {}) <= 0)", lc, rc), Ty::Bool)),
                        BinOp::Gt => return Ok((pre, format!("(keel_str_cmp({}, {}) > 0)", lc, rc), Ty::Bool)),
                        BinOp::Ge => return Ok((pre, format!("(keel_str_cmp({}, {}) >= 0)", lc, rc), Ty::Bool)),
                        _ => {}
                    }
                }
                if self.is_unit_enum(&eff_lt) && eff_lt == eff_rt && matches!(op, BinOp::Eq | BinOp::Ne) {
                    let cmp = if *op == BinOp::Eq { "==" } else { "!=" };
                    return Ok((pre, format!("(({}).tag {} ({}).tag)", lc, cmp, rc), Ty::Bool));
                }
                if eff_lt == Ty::U128 {
                    match op {
                        BinOp::Div => return Ok((pre, format!("keel_u128_div({}, {})", lc, rc), Ty::U128)),
                        BinOp::Mod => return Ok((pre, format!("keel_u128_mod({}, {})", lc, rc), Ty::U128)),
                        BinOp::Shl => {
                            if eff_rt == Ty::U128 {
                                return Ok((pre, format!("keel_u128_shl_u({}, {})", lc, rc), Ty::U128));
                            }
                            return Ok((pre, format!("keel_u128_shl({}, (int64_t)({}))", lc, rc), Ty::U128));
                        }
                        BinOp::Shr => {
                            if eff_rt == Ty::U128 {
                                return Ok((pre, format!("keel_u128_shr_u({}, {})", lc, rc), Ty::U128));
                            }
                            return Ok((pre, format!("keel_u128_shr({}, (int64_t)({}))", lc, rc), Ty::U128));
                        }
                        _ => {}
                    }
                }
                let has_u64 = eff_lt == Ty::U64 || eff_rt == Ty::U64;
                let both_unsigned = matches!(eff_lt, Ty::U16 | Ty::U32 | Ty::U64) && eff_lt == eff_rt;
                if *op == BinOp::Div || *op == BinOp::Mod {
                    let ufn = if *op == BinOp::Div { "keel_div_u64" } else { "keel_mod_u64" };
                    let sfn = if *op == BinOp::Div { "keel_div_i64" } else { "keel_mod_i64" };
                    if has_u64 || both_unsigned {
                        let call = format!("{}((uint64_t)({}), (uint64_t)({}))", ufn, lc, rc);
                        if eff_lt == Ty::U16 && eff_rt == Ty::U16 {
                            return Ok((pre, format!("(uint16_t)({})", call), Ty::U16));
                        }
                        if eff_lt == Ty::U32 && eff_rt == Ty::U32 {
                            return Ok((pre, format!("(uint32_t)({})", call), Ty::U32));
                        }
                        if eff_lt == Ty::U64 && eff_rt == Ty::U64 {
                            return Ok((pre, call, Ty::U64));
                        }
                        return Ok((pre, format!("(int64_t)({})", call), Ty::Int));
                    }
                    if eff_lt != Ty::Float && eff_rt != Ty::Float {
                        let res_ty = if matches!(lt, Ty::Newtype(_)) && eff_lt == Ty::Int && eff_rt == Ty::Int { lt } else { Ty::Int };
                        return Ok((pre, format!("{}({}, {})", sfn, lc, rc), res_ty));
                    }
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
                        if eff_lt == Ty::Float || eff_rt == Ty::Float {
                            if matches!(lt, Ty::Newtype(_)) { lt } else { Ty::Float }
                        } else if matches!(eff_lt, Ty::U16 | Ty::U32 | Ty::U64) && eff_lt == eff_rt {
                            eff_lt.clone()
                        } else if eff_lt == Ty::U128 {
                            Ty::U128
                        } else if matches!(eff_lt, Ty::Int | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64)
                            && matches!(eff_rt, Ty::Int | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64) {
                            if matches!(lt, Ty::Newtype(_)) && eff_lt == Ty::Int && eff_rt == Ty::Int { lt } else { Ty::Int }
                        } else {
                            lt
                        }
                    }
                };
                if matches!(op, BinOp::Shl | BinOp::Shr) {
                    let is_shl = *op == BinOp::Shl;
                    if res_ty == Ty::U16 {
                        let f = if is_shl { "keel_shl_u16" } else { "keel_shr_u16" };
                        return Ok((pre, format!("{}((uint16_t)({}), (uint64_t)({}))", f, lc, rc), Ty::U16));
                    }
                    if res_ty == Ty::U32 {
                        let f = if is_shl { "keel_shl_u32" } else { "keel_shr_u32" };
                        return Ok((pre, format!("{}((uint32_t)({}), (uint64_t)({}))", f, lc, rc), Ty::U32));
                    }
                    if res_ty == Ty::U64 {
                        let f = if is_shl { "keel_shl_u64" } else { "keel_shr_u64" };
                        return Ok((pre, format!("{}((uint64_t)({}), (uint64_t)({}))", f, lc, rc), Ty::U64));
                    }
                    if has_u64 {
                        let f = if is_shl { "keel_shl_u64" } else { "keel_shr_u64" };
                        return Ok((pre, format!("(int64_t)({}((uint64_t)({}), (uint64_t)({})))", f, lc, rc), Ty::Int));
                    }
                    if res_ty == Ty::Int {
                        let f = if is_shl { "keel_shl_i64" } else { "keel_shr_i64" };
                        return Ok((pre, format!("{}((int64_t)({}), (int64_t)({}))", f, lc, rc), Ty::Int));
                    }
                }
                if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
                    if eff_lt == Ty::U64 && eff_rt == Ty::Int {
                        return Ok((pre, format!("(keel_cmp_u64_i64((uint64_t)({}), (int64_t)({})) {} 0)", lc, rc, op_s), Ty::Bool));
                    }
                    if eff_lt == Ty::Int && eff_rt == Ty::U64 {
                        return Ok((pre, format!("(keel_cmp_i64_u64((int64_t)({}), (uint64_t)({})) {} 0)", lc, rc, op_s), Ty::Bool));
                    }
                }
                if res_ty == Ty::Int && has_u64 && !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::And | BinOp::Or) {
                    return Ok((pre, format!("((int64_t)(((uint64_t)({})) {} ((uint64_t)({}))))", lc, op_s, rc), res_ty));
                }
                if res_ty == Ty::Int && !has_u64 && !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::And | BinOp::Or) {
                    return Ok((pre, format!("(((int64_t)({})) {} ((int64_t)({})))", lc, op_s, rc), res_ty));
                }
                if res_ty == Ty::U16 {
                    return Ok((pre, format!("((uint16_t)(((uint32_t)({})) {} ((uint32_t)({}))))", lc, op_s, rc), res_ty));
                }
                Ok((pre, format!("(({}) {} ({}))", lc, op_s, rc), res_ty))
            }

            Expr::Inout { expr: inner, .. } => {
                self.check_writable(inner)?;
                if self.is_packed_field_place(inner) {
                    return Err("cannot pass a @packed struct field as inout".into());
                }
                if let Expr::Ident(name, _) = inner.as_ref() {
                    if let Some(lv) = self.lookup_var(name) {
                        if lv.is_ptr {
                            return Ok((String::new(), lv.c_name, lv.ty));
                        }
                    }
                }
                let saved = std::mem::replace(&mut self.inout_place, true);
                let result = self.emit_expr(inner, expected);
                self.inout_place = saved;
                let (pre, ic, it) = result?;
                let inner_addr = inner.as_ref() as *const Expr as usize;
                if self.packed_field_exprs.contains(&inner_addr) {
                    return Err("cannot pass a @packed struct field as inout".into());
                }
                if self.unaddressable_index_exprs.contains(&inner_addr) {
                    return Err(format!("cannot pass indexed {:?} element as inout", it));
                }
                if matches!(it, Ty::Str | Ty::Bytes) && self.heap_place(inner) && !self.guard_place(inner) {
                    return Err("cannot pass a heap-owned string field as inout".into());
                }
                if self.guard_place(inner) { self.invalidate_guard_views(inner); }
                Ok((pre, format!("(&({}))", ic), it))
            }

            Expr::Cast { expr: inner, ty, .. } => {
                let target_ty = self.resolve_type(self.cur_mod, ty);
                let (pre, ec, et) = self.emit_expr(inner, None)?;
                if contains_opaque(&et) || contains_opaque(&target_ty) ||
                    self.ownership_kinds_in(&et, &mut HashSet::new(), false).0 ||
                    self.ownership_kinds_in(&target_ty, &mut HashSet::new(), false).0 {
                    return Err(format!("illegal cast from {:?} to {:?}", et, target_ty));
                }
                if let Ty::Newtype(ref cn) = et {
                    let base = self.newtype_base(cn);
                    if target_ty == base {
                        return Ok((pre, ec, target_ty));
                    }
                }
                if let Ty::Newtype(ref cn) = target_ty {
                    let base = self.newtype_base(cn);
                    if et == base {
                        return Ok((pre, ec, target_ty));
                    }
                }
                if target_ty == Ty::Int && self.is_unit_enum(&et) {
                    return Ok((pre, format!("((int64_t)(({}).tag))", ec), Ty::Int));
                }
                if target_ty == Ty::U128 && et == Ty::Int {
                    return Ok((pre, format!("((KeelU128)(uint64_t)({}))", ec), Ty::U128));
                }
                if target_ty == Ty::Str {
                    return Ok((pre, self.val_to_str_expr(&ec, &et), Ty::Str));
                }
                if target_ty == Ty::Bytes && et == Ty::Str {
                    return Ok((pre, ec, Ty::Bytes));
                }
                let ct = self.c_type(&target_ty);
                Ok((pre, format!("(({})({}))", ct, ec), target_ty))
            }

            Expr::Field { obj, field, .. } => {
                // Module constant or function value: mod.CONST / mod.fn_name
                if let Expr::Ident(m_alias, _) = obj.as_ref() {
                    if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_alias.clone())) {
                        if let Some((cn, ty)) = self.const_lookup.get(&(target_mod, field.clone())).cloned() {
                            return Ok((String::new(), cn, ty));
                        }
                        if let Some(fn_cn) = self.fn_lookup.get(&(target_mod, field.clone())).cloned() {
                            return self.emit_fn_as_closure(&fn_cn);
                        }
                    }
                    // Enum unit variant: MyEnum.Variant
                    if let Some((ecn, TypeKind::Enum)) = self.type_lookup.get(&(self.cur_mod, m_alias.clone())).cloned() {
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
                            if let Some((ecn, TypeKind::Enum)) = self.type_lookup.get(&(target_mod, e_name.clone())).cloned() {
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
                let (po, oc, cleanup) = self.stage_protected(obj, po, oc, &ot);
                let is_protected = matches!(ot, Ty::Protected(k, _) if k.projects());
                let (po, oc, ot) = self.project_protected(po, oc, ot);
                let obj_addr = obj.as_ref() as *const Expr as usize;
                let obj_is_packed = match &ot {
                    Ty::Struct(scn) => self.structs.get(scn).is_some_and(|s| s.is_packed),
                    Ty::Boxed(inner) | Ty::Own(inner) | Ty::Shared(inner) => {
                        matches!(inner.as_ref(), Ty::Struct(scn) if self.structs.get(scn).is_some_and(|s| s.is_packed))
                    }
                    _ => false,
                };
                if obj_is_packed || self.packed_field_exprs.contains(&obj_addr) {
                    self.packed_field_exprs.insert(expr as *const Expr as usize);
                }
                let result: Result<_, String> = match &ot {
                    Ty::Struct(scn) => {
                        let fty = self
                            .structs
                            .get(scn)
                            .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                            .map(|(_, t, _, _)| t.clone())
                            .unwrap_or(Ty::Unknown);
                        Ok((po, format!("({}).{}", oc, field), fty))
                    }
                    Ty::Tuple(elems) => {
                        if let Ok(idx) = field.parse::<usize>() {
                            let fty = elems.get(idx).cloned().unwrap_or(Ty::Unknown);
                            Ok((po, format!("({}).f{}", oc, idx), fty))
                        } else { Ok((po, format!("({}).{}", oc, field), Ty::Unknown)) }
                    }
                    Ty::Boxed(inner) | Ty::Own(inner) | Ty::Shared(inner) => {
                        if let Ty::Struct(scn) = inner.as_ref() {
                            let fty = self
                                .structs
                                .get(scn)
                                .and_then(|s| s.fields.iter().find(|(n, _, _, _)| n == field))
                                .map(|(_, t, _, _)| t.clone())
                                .unwrap_or(Ty::Unknown);
                            let value = format!("({})->{}", oc, field);
                            let value = if !self.inout_place && matches!(ot, Ty::Shared(_)) && matches!(fty, Ty::Str | Ty::Bytes) {
                                format!("keel_str_copy({})", value)
                            } else { value };
                            return Ok((po, value, fty));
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
                    Ty::Str | Ty::Bytes if field == "len" => Ok((po, format!("({}).len", oc), Ty::Int)),
                    _ => Ok((po, format!("({}).{}", oc, field), Ty::Unknown)),
                };
                let result = result?;
                if self.inout_place && !cleanup.is_empty() { return Err("cannot pass a temporary protected owner as inout".into()); }
                let copy = !self.inout_place && (!cleanup.is_empty() || is_protected && matches!(result.2, Ty::Str | Ty::Bytes));
                if copy { self.owned_projections.insert(expr as *const Expr as usize); }
                self.finish_protected(result, &cleanup, copy)
            }

            Expr::Index { obj, idx, .. } => {
                let (po, oc, ot) = self.emit_expr(obj, None)?;
                let (po, oc, cleanup) = self.stage_protected(obj, po, oc, &ot);
                let is_protected = matches!(ot, Ty::Protected(k, _) if k.projects());
                let (po, oc, ot) = self.project_protected(po, oc, ot);
                let obj_addr = obj.as_ref() as *const Expr as usize;
                let obj_is_packed = match &ot {
                    Ty::Struct(scn) => self.structs.get(scn).is_some_and(|s| s.is_packed),
                    Ty::Boxed(inner) | Ty::Own(inner) | Ty::Shared(inner) => {
                        matches!(inner.as_ref(), Ty::Struct(scn) if self.structs.get(scn).is_some_and(|s| s.is_packed))
                    }
                    _ => false,
                };
                if obj_is_packed || self.packed_field_exprs.contains(&obj_addr) {
                    self.packed_field_exprs.insert(expr as *const Expr as usize);
                }
                self.cleanup_scopes.push(CleanupScope { cleanups: vec![cleanup.clone()], is_loop: false });
                let (pi, ic, _) = self.emit_expr(idx, Some(&Ty::Int))?;
                self.cleanup_scopes.pop();
                let pre = format!("{}{}", po, pi);
                let result: Result<_, String> = match ot {
                    Ty::List(elem_t) => {
                        let ect = self.c_type(&elem_t);
                        Ok((
                            pre,
                            format!("(*({} *)keel_list_get_ptr_sized({}, {}, (int32_t)sizeof({})))", ect, oc, ic, ect),
                            *elem_t,
                        ))
                    }
                    Ty::Vec(elem_t) => {
                        if self.inout_place && *elem_t == Ty::Int {
                            Ok((pre, format!("(*keel_intvec_get_ptr_mut({}, {}))", oc, ic), Ty::Int))
                        } else if *elem_t == Ty::Str {
                            self.unaddressable_index_exprs.insert(expr as *const Expr as usize);
                            Ok((pre, format!("keel_strvec_get({}, {})", oc, ic), Ty::Str))
                        } else if *elem_t == Ty::Bytes {
                            self.unaddressable_index_exprs.insert(expr as *const Expr as usize);
                            Ok((pre, format!("keel_strvec_get({}, {})", oc, ic), Ty::Bytes))
                        } else {
                            if *elem_t != Ty::Int && !self.heap_element_boxed(&elem_t) {
                                self.unaddressable_index_exprs.insert(expr as *const Expr as usize);
                            }
                            let raw = format!("keel_intvec_get({}, {})", oc, ic);
                            let unpacked = self.heap_element_unpack(&raw, &elem_t);
                            Ok((pre, unpacked, *elem_t))
                        }
                    }
                    Ty::Str | Ty::Bytes => {
                        self.unaddressable_index_exprs.insert(expr as *const Expr as usize);
                        Ok((pre, format!("keel_str_byte_at({}, {})", oc, ic), Ty::Byte))
                    }
                    _ => Ok((pre, format!("({})[{}]", oc, ic), Ty::Unknown)),
                };
                let result = result?;
                if self.inout_place && !cleanup.is_empty() { return Err("cannot pass a temporary protected owner as inout".into()); }
                let copy = !self.inout_place && (!cleanup.is_empty() || is_protected && matches!(result.2, Ty::Str | Ty::Bytes));
                if copy { self.owned_projections.insert(expr as *const Expr as usize); }
                self.finish_protected(result, &cleanup, copy)
            }

            Expr::TupleLit { elems, .. } => {
                let exp_elems = match expected {
                    Some(Ty::Tuple(es)) => Some(es.clone()),
                    _ => None,
                };
                self.begin_call();
                let mut transfers = String::new();
                let mut pre = String::new();
                let mut elem_cs = Vec::new();
                let mut elem_tys = Vec::new();
                for (idx, e) in elems.iter().enumerate() {
                    let hint = exp_elems
                        .as_ref()
                        .and_then(|es| es.get(idx))
                        .filter(|t| **t != Ty::Unknown);
                    let (pe, ec, et) = self.emit_owned_expr(e, hint)?;
                    pre.push_str(&pe);
                    let final_ty = hint.cloned().unwrap_or(et.clone());
                    let coerced = self.coerce_ret(ec, &et, &final_ty);
                    let temp = format!("__field_{}", self.next_tmp());
                    let ct = self.c_type(&final_ty);
                    pre.push_str(&format!("{ct} {temp} = {coerced};\n"));
                    if idx + 1 < elems.len() { self.stage_field(&mut pre, &mut transfers, &final_ty, &temp); }
                    elem_cs.push(format!(".f{idx} = {temp}"));
                    elem_tys.push(final_ty);
                }
                self.cleanup_scopes.pop();
                pre.push_str(&transfers);
                let tup_ty = Ty::Tuple(elem_tys);
                let ct = self.c_type(&tup_ty);
                Ok((pre, format!("(({}){{ {} }})", ct, elem_cs.join(", ")), tup_ty))
            }

            Expr::StructLit { name, fields, .. } => {
                let scn = self.resolve_struct_cname(name)?;
                let si = self.structs.get(&scn).cloned().ok_or_else(|| format!("unknown struct '{}'", name))?;
                let sv = format!("__st_{}", self.next_tmp());
                let mut pre = format!("{} {};\nmemset(&{}, 0, sizeof({}));\n", scn, sv, sv, sv);
                self.begin_call();
                let mut transfers = String::new();
                let mut provided = HashSet::new();
                for (fname, fexpr) in fields {
                    provided.insert(fname.clone());
                    let fty = si
                        .fields
                        .iter()
                        .find(|(n, _, _, _)| n == fname)
                        .map(|(_, t, _, _)| t.clone());
                    let (pf, fc, ft) = self.emit_owned_expr(fexpr, fty.as_ref())?;
                    pre.push_str(&pf);
                    let coerced = if let Some(ref target) = fty {
                        self.coerce_ret(fc, &ft, target)
                    } else {
                        fc
                    };
                    let place = format!("{sv}.{fname}");
                    pre.push_str(&format!("{place} = {coerced};\n"));
                    self.stage_field(&mut pre, &mut transfers, &ft, &place);
                }
                // Apply default values for omitted struct fields
                for (fname, fty, _, def) in &si.fields {
                    if !provided.contains(fname) {
                        if let Some(de) = def {
                            let (pd, dc, dt) = self.emit_owned_expr(de, Some(fty))?;
                            pre.push_str(&pd);
                            let coerced = self.coerce_ret(dc, &dt, fty);
                            let place = format!("{sv}.{fname}");
                            pre.push_str(&format!("{place} = {coerced};\n"));
                            self.stage_field(&mut pre, &mut transfers, fty, &place);
                        } else if self.requires_initializer(fty, &mut HashSet::new()) {
                            return Err(format!("missing initializer for managed field '{}.{}'; use Option to allow absence", name, fname));
                        }
                    }
                }
                self.cleanup_scopes.pop();
                pre.push_str(&transfers);
                Ok((pre, sv, Ty::Struct(scn)))
            }

            Expr::ListLit { elems, .. } => {
                let elem_hint = match expected {
                    Some(Ty::List(e)) if **e != Ty::Unknown => Some((**e).clone()),
                    _ => None,
                };
                self.begin_call();
                let mut emitted = Vec::new();
                let mut inferred_elem = elem_hint.clone();
                let mut pre = String::new();
                let mut transfers = String::new();
                for e in elems {
                    let (pe, ec, et) = self.emit_owned_expr(e, inferred_elem.as_ref())?;
                    if inferred_elem.is_none() && et != Ty::Unknown { inferred_elem = Some(et.clone()); }
                    let ty = inferred_elem.as_ref().unwrap_or(&et);
                    let tmp = format!("__le_{}", self.next_tmp());
                    let coerced = self.coerce_ret(ec, &et, ty);
                    pre.push_str(&format!("{pe}{} {tmp} = {coerced};\n", self.c_type(ty)));
                    self.stage_field(&mut pre, &mut transfers, ty, &tmp);
                    emitted.push(tmp);
                }
                self.cleanup_scopes.pop();
                let ety = inferred_elem.unwrap_or(Ty::Int);
                let ect = self.c_type(&ety);
                let lv = format!("__ll_{}", self.next_tmp());
                let alloc = format!("keel_list_new((int32_t)sizeof({ect}), {})", emitted.len().max(4));
                let ctor = self.track_list(alloc, &ety);
                pre.push_str(&format!("KeelList {lv} = {ctor};\n"));
                for ev in emitted {
                    pre.push_str(&format!("keel_list_push_sized(&{lv}, &{ev}, (int32_t)sizeof({ect}));\n"));
                }
                pre.push_str(&transfers);
                Ok((pre, lv, Ty::List(Box::new(ety))))
            }

            Expr::Call { callee, args, line } => self.emit_call(callee, args, expected, *line),

            Expr::Block(blk) | Expr::Unsafe(blk) => {
                let old_unsafe = self.unsafe_context;
                self.unsafe_context |= matches!(expr, Expr::Unsafe(_));
                let result = self.emit_block(blk, expected);
                self.unsafe_context = old_unsafe;
                let (code, tail, ty) = result?;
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
                let entry = self.moved.clone();
                let (tc, ttail, tty) = self.emit_block(then_blk, expected)?;
                let then_moved = std::mem::replace(&mut self.moved, entry.clone());
                if !Self::block_exits(then_blk) && else_blk.is_none() { self.moved.extend(then_moved.clone()); }
                if let Some(eb) = else_blk {
                    let exp_else = expected.or(if ttail.is_some() { Some(&tty) } else { None });
                    let (ec, etail, ety) = self.emit_block(eb, exp_else)?;
                    if Self::block_exits(eb) { self.moved = entry; }
                    if !Self::block_exits(then_blk) { self.moved.extend(then_moved); }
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

            Expr::IfLet {
                pat,
                scrutinee,
                then_blk,
                else_blk,
                ..
            } => {
                let (ps, sc, st, borrowed) = self.emit_pattern_scrutinee(scrutinee)?;
                let sct = self.c_type(&st);
                let sv = format!("__ils_{}", self.next_tmp());
                let mut pre_hdr = format!("{}{} {} = {};\n", ps, sct, sv, sc);
                let (sv, drop) = self.bind_scrutinee(sv, &st, borrowed, &mut pre_hdr);

                self.scopes.push(HashMap::new());
                let (cond, bind_code, cleanups) = self.emit_owned_pattern(&sv, &st, pat, &drop)?;
                self.bind_pattern_string_loans(scrutinee);
                let entry = self.moved.clone();
                let (tc, ttail, tty) = self.emit_block_ex(then_blk, expected, false, cleanups)?;
                let then_moved = std::mem::replace(&mut self.moved, entry.clone());
                if !Self::block_exits(then_blk) && else_blk.is_none() { self.moved.extend(then_moved.clone()); }
                self.scopes.pop();
                let tc_full = format!("{}{}", bind_code, tc);

                if let Some(eb) = else_blk {
                    let exp_else = expected.or(if tty != Ty::Unit && tty != Ty::Unknown {
                        Some(&tty)
                    } else {
                        None
                    });
                    let cleanups = if drop.is_empty() { Vec::new() } else { vec![drop.clone()] };
                    let (ec, etail, ety) = self.emit_block_ex(eb, exp_else, false, cleanups)?;
                    if Self::block_exits(eb) { self.moved = entry; }
                    if !Self::block_exits(then_blk) { self.moved.extend(then_moved); }
                    match (ttail, etail) {
                        (Some(tt), Some(et))
                            if tty != Ty::Unit
                                || ety != Ty::Unit
                                || expected.map(|e| *e != Ty::Unit).unwrap_or(false) =>
                        {
                            let res_ty = if let Some(exp) = expected {
                                exp.clone()
                            } else if tty != Ty::Unit && tty != Ty::Unknown {
                                tty.clone()
                            } else {
                                ety.clone()
                            };
                            let ct = self.c_type(&res_ty);
                            let iv = format!("__ifl_{}", self.next_tmp());
                            let tt_c = self.coerce_ret(tt, &tty, &res_ty);
                            let et_c = self.coerce_ret(et, &ety, &res_ty);
                            return Ok((
                                format!(
                                    "{}{} {};\nif ({}) {{\n{}{} = {};\n}} else {{\n{}{} = {};\n}}\n",
                                    pre_hdr, ct, iv, cond, tc_full, iv, tt_c, ec, iv, et_c
                                ),
                                iv,
                                res_ty,
                            ));
                        }
                        (tt_opt, et_opt) => {
                            let mut tc2 = tc_full;
                            if let Some(t) = tt_opt {
                                if !t.is_empty() && t != "0" { tc2.push_str(&format!("(void)({});\n", t)); }
                            }
                            let mut ec2 = ec;
                            if let Some(t) = et_opt {
                                if !t.is_empty() && t != "0" { ec2.push_str(&format!("(void)({});\n", t)); }
                            }
                            return Ok((
                                format!("{}if ({}) {{\n{}}} else {{\n{}}}\n", pre_hdr, cond, tc2, ec2),
                                "0".to_string(),
                                Ty::Unit,
                            ));
                        }
                    }
                } else {
                    let mut tc2 = tc_full;
                    if let Some(t) = ttail {
                        if !t.is_empty() && t != "0" { tc2.push_str(&format!("(void)({});\n", t)); }
                    }
                    Ok((
                        format!("{}if ({}) {{\n{}}} else {{\n{}}}\n", pre_hdr, cond, tc2, drop),
                        "0".to_string(),
                        Ty::Unit,
                    ))
                }
            }

            Expr::Arena { body, line } => {
                let mut pre = "keel_arena_save();\n".to_string();
                let (bc, btail, bty) = self.emit_block_ex(
                    body,
                    expected,
                    false,
                    vec!["keel_arena_restore();\n".to_string()],
                )?;
                if btail.is_some() && self.ty_uses_arena(&bty) {
                    return Err(format!(
                        "{}:{}: cannot return arena-allocated type from 'arena' block",
                        self.prog.modules[self.cur_mod].file.path, line
                    ));
                }
                pre.push_str(&bc);
                if let Some(bt) = btail {
                    Ok((pre, bt, bty))
                } else {
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
            }

            Expr::Match { scrutinee, arms, .. } => self.emit_match(scrutinee, arms, expected),

            Expr::Try { expr: inner, line } => {
                let (pi, ic, it) = self.emit_owned_expr(inner, None)?;
                let ok_ty = match it {
                    Ty::Result(ok) => *ok,
                    _ => return Err(format!(
                        "{}:{}: '?' requires a Result operand",
                        self.prog.modules[self.cur_mod].file.path, line
                    )),
                };
                let rct = self.c_type(&Ty::Result(Box::new(ok_ty.clone())));
                let fn_ret_c = self.c_type(&self.cur_fn_ret.clone());
                let rv = format!("__try_{}", self.next_tmp());
                let cleanups = self.emit_all_cleanups();
                let pre = format!(
                    "{}{} {} = {};\nif (!{}.is_ok) {{\n{}    return ({}){{ .is_ok = false, .err = {}.err }};\n}}\n",
                    pi, rct, rv, ic, rv, cleanups, fn_ret_c, rv
                );
                Ok((pre, format!("{}.ok", rv), ok_ty))
            }

            Expr::Catch {
                expr: inner,
                err_var,
                body,
                ..
            } => {
                let (pi, ic, it) = self.emit_owned_expr(inner, None)?;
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
                        drop_skip_var: String::new(),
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
                let (pl, lc, lt) = self.emit_owned_expr(left, None)?;
                let inner_ty = match lt {
                    Ty::Option(i) => *i,
                    other => other,
                };
                let (pr, rc, rt) = self.emit_owned_expr(right, Some(&inner_ty))?;
                let oct = self.c_type(&Ty::Option(Box::new(inner_ty.clone())));
                let ict = self.c_type(&inner_ty);
                let ov = format!("__opt_{}", self.next_tmp());
                let outv = format!("__coal_{}", self.next_tmp());
                let rc_c = self.coerce_ret(rc, &rt, &inner_ty);
                let pre = format!(
                    "{}{} {} = {};\n{} {};\nif ({}) {{ {} = {}; }} else {{ {}{} = {}; }}\n",
                    pl, oct, ov, lc, ict, outv, Self::option_test(&ov, &inner_ty), outv, Self::option_value(&ov, &inner_ty), pr, outv, rc_c
                );
                Ok((pre, outv, inner_ty))
            }

            Expr::With { bindings, body, line } => {
                let mut pre = String::new();
                let mut restores: Vec<String> = Vec::new();
                for (cap_name, val) in bindings {
                    let cap_info = self.resolve_cap(self.cur_mod, cap_name).ok_or_else(|| {
                        format!(
                            "{}:{}: unknown capability '{}'",
                            self.prog.modules[self.cur_mod].file.path, line, cap_name
                        )
                    })?;
                    let (pv, vc, vt) = self.emit_expr(val, Some(&cap_info.ty))?;
                    pre.push_str(&pv);
                    if vt != Ty::Unknown && cap_info.ty != Ty::Unknown && vt != cap_info.ty {
                        return Err(format!(
                            "{}:{}: capability '{}' expects {:?}, got {:?}",
                            self.prog.modules[self.cur_mod].file.path, line, cap_name, cap_info.ty, vt
                        ));
                    }
                    let vc_coerced = self.coerce_ret(vc, &vt, &cap_info.ty);
                    let boxed = match &cap_info.ty {
                        Ty::Int | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) | Ty::Unit => {
                            format!("(int64_t)({})", vc_coerced)
                        }
                        Ty::Bool => format!("(int64_t)(({}) ? 1 : 0)", vc_coerced),
                        Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64 => format!("(int64_t)({})", vc_coerced),
                        Ty::Float => format!("keel_float_to_bits({})", vc_coerced),
                        Ty::Shared(_) | Ty::Own(_) | Ty::Weak(_) | Ty::Boxed(_) => {
                            format!("(int64_t)(intptr_t)({})", vc_coerced)
                        }
                        _ => {
                            let ct = self.c_type(&cap_info.ty);
                            let bv = format!("__capv_{}", self.next_tmp());
                            pre.push_str(&format!("{} {} = {};\n", ct, bv, vc_coerced));
                            format!("(int64_t)(intptr_t)&{}", bv)
                        }
                    };
                    let had_v = format!("__ch_{}", self.next_tmp());
                    let prev_v = format!("__cp_{}", self.next_tmp());
                    pre.push_str(&format!(
                        "bool {} = keel_cap_has({});\nint64_t {} = keel_cap_swap({}, {});\n",
                        had_v, cap_info.id, prev_v, cap_info.id, boxed
                    ));
                    restores.push(format!(
                        "keel_cap_restore({}, {}, {});\n",
                        cap_info.id, had_v, prev_v
                    ));
                }
                let (bc, btail, bty) = self.emit_block_ex(body, expected, false, restores)?;
                pre.push_str(&bc);
                if let Some(bt) = btail {
                    Ok((pre, bt, bty))
                } else {
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
            }

            Expr::Lambda { params, body, .. } => self.emit_lambda(params, body, expected, false),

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
                Ok((pre, mv, Ty::Map(Box::new(val_ty), false)))
            }
        }
    }

    fn emit_fn_as_closure(&mut self, fn_cn: &str) -> Result<(String, String, Ty), String> {
        if matches!(fn_cn, "m_std_http__serve" | "m_std_net__serve") {
            return Err("worker callback API must be called directly".into());
        }
        let sig = match self.fns.get(fn_cn).cloned() {
            Some(s) => s,
            None => return Ok((String::new(), "((KeelClosure){0})".to_string(), Ty::Fn(vec![], Box::new(Ty::Unit)))),
        };
        if sig.is_unsafe {
            return Err(format!("@unsafe function '{}' cannot be used as a safe function value", fn_cn));
        }
        let wrap_name = format!("__fnwrap_{}", fn_cn);
        let param_tys: Vec<Ty> = sig.params.iter().map(|(_, t, _, _)| t.clone()).collect();
        if self.needed_helpers.insert(wrap_name.clone()) {
            let ret_c = self.c_type(&sig.ret);
            let mut pdecls = vec!["void *__env_raw".to_string()];
            let mut pargs = Vec::new();
            for (i, param) in sig.params.iter().enumerate() {
                let pct = self.c_type(&param.1);
                pdecls.push(format!("{} __a{}", pct, i));
                pargs.push(format!("__a{}", i));
                if !sig.is_extern && Self::inout_persists(param) { pargs.push("false".into()); }
            }
            let hdr = format!("static {} {}({})", ret_c, wrap_name, pdecls.join(", "));
            self.lifted_decls.push_str(&format!("{};\n", hdr));
            let call_s = format!("{}({})", sig.c_name, pargs.join(", "));
            if sig.is_extern && sig.ret == Ty::Unit {
                self.lifted_defs.push_str(&format!(
                    "{} {{\n    (void)__env_raw;\n    {};\n    return 0;\n}}\n\n",
                    hdr, call_s
                ));
            } else {
                self.lifted_defs.push_str(&format!(
                    "{} {{\n    (void)__env_raw;\n    return {};\n}}\n\n",
                    hdr, call_s
                ));
            }
        }
        Ok((
            String::new(),
            format!("((KeelClosure){{ .fn = (void *){}, .env = NULL }})", wrap_name),
            Ty::Fn(param_tys, Box::new(sig.ret)),
        ))
    }

    fn collect_free_idents_expr(
        &self,
        expr: &Expr,
        bound: &HashSet<String>,
        out: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        match expr {
            Expr::Ident(name, _) => {
                if !bound.contains(name) && self.lookup_var(name).is_some() && seen.insert(name.clone()) {
                    out.push(name.clone());
                }
            }
            Expr::InterpStr(parts) => {
                for p in parts {
                    if let ExprInterpPart::Expr(e) = p {
                        self.collect_free_idents_expr(e, bound, out, seen);
                    }
                }
            }
            Expr::Unary { expr: e, .. } | Expr::Try { expr: e, .. } | Expr::Cast { expr: e, .. } | Expr::Inout { expr: e, .. } => {
                self.collect_free_idents_expr(e, bound, out, seen);
            }
            Expr::Binary { left, right, .. } | Expr::Coalesce { left, right, .. } => {
                self.collect_free_idents_expr(left, bound, out, seen);
                self.collect_free_idents_expr(right, bound, out, seen);
            }
            Expr::Call { callee, args, .. } => {
                self.collect_free_idents_expr(callee, bound, out, seen);
                for a in args {
                    self.collect_free_idents_expr(&a.value, bound, out, seen);
                }
            }
            Expr::Field { obj, .. } => {
                self.collect_free_idents_expr(obj, bound, out, seen);
            }
            Expr::Index { obj, idx, .. } => {
                self.collect_free_idents_expr(obj, bound, out, seen);
                self.collect_free_idents_expr(idx, bound, out, seen);
            }
            Expr::StructLit { fields, .. } => {
                for (_, fe) in fields {
                    self.collect_free_idents_expr(fe, bound, out, seen);
                }
            }
            Expr::ListLit { elems, .. } | Expr::TupleLit { elems, .. } => {
                for e in elems {
                    self.collect_free_idents_expr(e, bound, out, seen);
                }
            }
            Expr::MapLit { entries, .. } => {
                for (k, v) in entries {
                    self.collect_free_idents_expr(k, bound, out, seen);
                    self.collect_free_idents_expr(v, bound, out, seen);
                }
            }
            Expr::If { cond, then_blk, else_blk, .. } => {
                self.collect_free_idents_expr(cond, bound, out, seen);
                self.collect_free_idents_block(then_blk, bound, out, seen);
                if let Some(eb) = else_blk {
                    self.collect_free_idents_block(eb, bound, out, seen);
                }
            }
            Expr::IfLet { pat, scrutinee, then_blk, else_blk, .. } => {
                self.collect_free_idents_expr(scrutinee, bound, out, seen);
                let mut b2 = bound.clone();
                Self::bind_pattern_names(pat, &mut b2);
                self.collect_free_idents_block(then_blk, &b2, out, seen);
                if let Some(eb) = else_blk {
                    self.collect_free_idents_block(eb, bound, out, seen);
                }
            }
            Expr::Arena { body, .. } | Expr::Block(body) | Expr::Unsafe(body) => {
                self.collect_free_idents_block(body, bound, out, seen);
            }
            Expr::Match { scrutinee, arms, .. } => {
                self.collect_free_idents_expr(scrutinee, bound, out, seen);
                for arm in arms {
                    let mut b2 = bound.clone();
                    Self::bind_pattern_names(&arm.pat, &mut b2);
                    self.collect_free_idents_expr(&arm.body, &b2, out, seen);
                }
            }
            Expr::Catch { expr: e, err_var, body, .. } => {
                self.collect_free_idents_expr(e, bound, out, seen);
                let mut b2 = bound.clone();
                b2.insert(err_var.clone());
                self.collect_free_idents_block(body, &b2, out, seen);
            }
            Expr::With { bindings, body, .. } => {
                for (_, v) in bindings {
                    self.collect_free_idents_expr(v, bound, out, seen);
                }
                self.collect_free_idents_block(body, bound, out, seen);
            }
            Expr::Lambda { params, body, .. } => {
                let mut b2 = bound.clone();
                for (pn, _) in params {
                    b2.insert(pn.clone());
                }
                self.collect_free_idents_expr(body, &b2, out, seen);
            }
            _ => {}
        }
    }

    fn bind_pattern_names(pat: &Pattern, bound: &mut HashSet<String>) {
        match pat {
            Pattern::Ident(n) | Pattern::Some(n) | Pattern::Ok(n) | Pattern::Err(n) => {
                if n != "_" {
                    bound.insert(n.clone());
                }
            }
            Pattern::Enum { bindings, .. } => {
                for b in bindings {
                    if b != "_" {
                        bound.insert(b.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_free_idents_block(
        &self,
        blk: &Block,
        bound: &HashSet<String>,
        out: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        let mut cur_bound = bound.clone();
        for stmt in &blk.stmts {
            match stmt {
                Stmt::Let { name, value, .. } => {
                    self.collect_free_idents_expr(value, &cur_bound, out, seen);
                    cur_bound.insert(name.clone());
                }
                Stmt::LetTuple { names, value, .. } => {
                    self.collect_free_idents_expr(value, &cur_bound, out, seen);
                    for n in names {
                        if n != "_" {
                            cur_bound.insert(n.clone());
                        }
                    }
                }
                Stmt::Assign { target, value, .. } => {
                    self.collect_free_idents_expr(target, &cur_bound, out, seen);
                    self.collect_free_idents_expr(value, &cur_bound, out, seen);
                }
                Stmt::Expr(e) | Stmt::Defer { body: e, .. } => {
                    self.collect_free_idents_expr(e, &cur_bound, out, seen);
                }
                Stmt::Return(Some(e), _) => {
                    self.collect_free_idents_expr(e, &cur_bound, out, seen);
                }
                Stmt::While { cond, body, .. } => {
                    self.collect_free_idents_expr(cond, &cur_bound, out, seen);
                    self.collect_free_idents_block(body, &cur_bound, out, seen);
                }
                Stmt::WhileLet { pat, scrutinee, body, .. } => {
                    self.collect_free_idents_expr(scrutinee, &cur_bound, out, seen);
                    let mut b2 = cur_bound.clone();
                    Self::bind_pattern_names(pat, &mut b2);
                    self.collect_free_idents_block(body, &b2, out, seen);
                }
                Stmt::ForRange { var, start, end, body, .. } => {
                    self.collect_free_idents_expr(start, &cur_bound, out, seen);
                    self.collect_free_idents_expr(end, &cur_bound, out, seen);
                    let mut b2 = cur_bound.clone();
                    b2.insert(var.clone());
                    self.collect_free_idents_block(body, &b2, out, seen);
                }
                Stmt::ForIn { var, tuple_vars, iter, body, .. } => {
                    self.collect_free_idents_expr(iter, &cur_bound, out, seen);
                    let mut b2 = cur_bound.clone();
                    if tuple_vars.is_empty() {
                        b2.insert(var.clone());
                    } else {
                        for n in tuple_vars {
                            if n != "_" {
                                b2.insert(n.clone());
                            }
                        }
                    }
                    self.collect_free_idents_block(body, &b2, out, seen);
                }
                _ => {}
            }
        }
        if let Some(t) = &blk.tail {
            self.collect_free_idents_expr(t, &cur_bound, out, seen);
        }
    }

    fn emit_lambda(
        &mut self,
        params: &[(String, Option<TypeExpr>)],
        body: &Expr,
        expected: Option<&Ty>,
        deferred: bool,
    ) -> Result<(String, String, Ty), String> {
        let outer_probe = std::mem::take(&mut self.needs_stack_probe);
        let exp_ps: Vec<Ty> = match expected {
            Some(Ty::Fn(ps, _)) => ps.clone(),
            _ => vec![],
        };
        let exp_ret: Option<Ty> = match expected {
            Some(Ty::Fn(_, r)) if **r != Ty::Unknown => Some((**r).clone()),
            _ => None,
        };
        let mut param_tys = Vec::new();
        let mut bound = HashSet::new();
        for (i, (pname, opt_te)) in params.iter().enumerate() {
            bound.insert(pname.clone());
            let pty = if let Some(te) = opt_te {
                self.resolve_type(self.cur_mod, te)
            } else {
                exp_ps.get(i).cloned().filter(|t| *t != Ty::Unknown).unwrap_or(Ty::Int)
            };
            param_tys.push(pty);
        }

        let mut free_names = Vec::new();
        let mut seen = HashSet::new();
        self.collect_free_idents_expr(body, &bound, &mut free_names, &mut seen);

        let mut captures: Vec<(String, LocalVar, bool)> = Vec::new();
        for name in free_names {
            if let Some(lv) = self.lookup_var(&name) {
                let by_ptr = deferred || lv.is_mut || lv.is_ptr;
                captures.push((name, lv, by_ptr));
            }
        }

        let managed_env = !deferred && captures.iter().any(|(_, local, _)| self.has_ownership(&local.ty) || self.ty_uses_arena(&local.ty))
            && captures.iter().all(|(_, local, by_ptr)| !*by_ptr && !self.ownership_kinds(&local.ty).1 &&
                (self.concurrency_safe(&local.ty, Concurrency::Syncable) || !self.ty_uses_arena(&local.ty)));

        let cl_id = self.next_tmp();
        let cl_name = format!("__cl_{}", cl_id);
        let env_type = format!("KeelEnv_{}", cl_id);
        let mut pre = String::new();
        let env_arg = if captures.is_empty() {
            "NULL".to_string()
        } else {
            let mut struct_def = String::from("typedef struct { ");
            let mut init_parts = Vec::new();
            for (name, lv, by_ptr) in &captures {
                let ct = self.c_type(&lv.ty);
                let field = format!("c_{}", sanitize_c_ident(name));
                if *by_ptr {
                    struct_def.push_str(&format!("{} *{}; ", ct, field));
                    let init_expr = if lv.is_ptr {
                        lv.c_name.clone()
                    } else {
                        format!("&{}", lv.c_name)
                    };
                    init_parts.push(format!(".{} = {}", field, init_expr));
                    if let Some(flag) = self.inout_persist.get(&lv.c_name) {
                        struct_def.push_str(&format!("bool persist_{}; ", field));
                        init_parts.push(format!(".persist_{} = {}", field, flag));
                    }
                } else {
                    struct_def.push_str(&format!("{} {}; ", ct, field));
                    init_parts.push(format!(".{} = {}", field, lv.c_name));
                }
            }
            struct_def.push_str(&format!("}} {};\n", env_type));
            self.lifted_decls.push_str(&struct_def);
            let ev_var = format!("__ev_{}", cl_id);
            if managed_env {
                let drop = format!("__cl_drop_{}", cl_id);
                self.lifted_decls.push_str(&format!("static void {}(void *);\n", drop));
                let mut drops = String::new();
                for (name, local, _) in captures.iter().rev() {
                    let field = format!("env->c_{}", sanitize_c_ident(name));
                    drops.push_str(&self.ownership_code(&field, &local.ty, "capture_drop"));
                }
                self.lifted_defs.push_str(&format!("static void {}(void *raw) {{ {} *env = raw;\n{}}}\n", drop, env_type, drops));
                pre.push_str(&format!("{} *{} = keel_shared_alloc_drop(sizeof({}), {});\n*{} = ({}){{ {} }};\n",
                    env_type, ev_var, env_type, drop, ev_var, env_type, init_parts.join(", ")));
                for (name, local, _) in &captures {
                    let field = format!("{}->c_{}", ev_var, sanitize_c_ident(name));
                    pre.push_str(&self.ownership_code(&field, &local.ty, "retain"));
                    pre.push_str(&self.ownership_code(&field, &local.ty, "persist"));
                }
                ev_var
            } else {
                pre.push_str(&format!("{} {} = {{ {} }};\n", env_type, ev_var, init_parts.join(", ")));
                format!("&{}", ev_var)
            }
        };

        // Save enclosing function state and emit closure body
        let saved_scopes = std::mem::take(&mut self.scopes);
        let saved_moved = std::mem::take(&mut self.moved);
        let saved_loans = std::mem::take(&mut self.string_loans);
        let saved_loan_exprs = std::mem::take(&mut self.string_loan_exprs);
        let saved_cleanups = std::mem::take(&mut self.cleanup_scopes);
        let saved_ret = std::mem::replace(&mut self.cur_fn_ret, exp_ret.clone().unwrap_or(Ty::Unknown));
        let saved_fallible = std::mem::replace(&mut self.cur_fn_fallible, false);
        let saved_unsafe = std::mem::replace(&mut self.unsafe_context, false);
        let saved_heap_receiver = std::mem::replace(&mut self.heap_receiver, false);
        let saved_inout_persist = std::mem::take(&mut self.inout_persist);

        self.scopes.push(HashMap::new());
        self.cleanup_scopes.push(CleanupScope {
            cleanups: Vec::new(),
            is_loop: false,
        });
        for (name, lv, by_ptr) in &captures {
            let field = format!("__env->c_{}", sanitize_c_ident(name));
            if saved_inout_persist.contains_key(&lv.c_name) {
                self.inout_persist.insert(field.clone(), format!("__env->persist_c_{}", sanitize_c_ident(name)));
            }
            self.scopes.last_mut().unwrap().insert(
                name.clone(),
                LocalVar {
                    c_name: field,
                    ty: lv.ty.clone(),
                    is_mut: *by_ptr,
                    is_ptr: *by_ptr,
                    drop_skip_var: String::new(),
                },
            );
        }
        let mut pdecls = vec!["void *__env_raw".to_string()];
        for ((pname, _), pty) in params.iter().zip(param_tys.iter()) {
            let pct = self.c_type(pty);
            let c_pn = format!("p_{}_{}", sanitize_c_ident(pname), self.next_tmp());
            pdecls.push(format!("{} {}", pct, c_pn));
            self.scopes.last_mut().unwrap().insert(
                pname.clone(),
                LocalVar {
                    c_name: c_pn,
                    ty: pty.clone(),
                    is_mut: false,
                    is_ptr: false,
                    drop_skip_var: String::new(),
                },
            );
        }

        let body_res = self.emit_owned_expr(body, exp_ret.as_ref());
        let cl_cleanups = self.cleanup_scopes.pop().unwrap();

        // Restore enclosing state before handling potential error
        self.scopes = saved_scopes;
        self.moved = saved_moved;
        self.string_loans = saved_loans;
        self.string_loan_exprs = saved_loan_exprs;
        self.cleanup_scopes = saved_cleanups;
        self.cur_fn_ret = saved_ret;
        self.cur_fn_fallible = saved_fallible;
        self.unsafe_context = saved_unsafe;
        self.heap_receiver = saved_heap_receiver;
        self.inout_persist = saved_inout_persist;

        let (b_pre, b_val, b_ty) = body_res?;
        let ret_ty = exp_ret.unwrap_or_else(|| {
            if b_ty == Ty::Unknown { Ty::Unit } else { b_ty.clone() }
        });
        let ret_c = self.c_type(&ret_ty);
        let hdr = format!("static {} {}({})", if deferred { "void" } else { &ret_c }, cl_name, pdecls.join(", "));
        self.lifted_decls.push_str(&format!("{};\n", hdr));

        let mut def = format!("{} {{\n", hdr);
        if captures.is_empty() {
            def.push_str("    (void)__env_raw;\n");
        } else {
            def.push_str(&format!("    {} *__env = ({} *)__env_raw;\n", env_type, env_type));
        }
        if self.needs_stack_probe || self.ownership_kinds_in(&ret_ty, &mut HashSet::new(), false).0 { def.push_str("keel_stack_probe();\n"); }
        def.push_str(&b_pre);
        let mut cleanup_c = String::new();
        for c in cl_cleanups.cleanups.iter().rev() {
            cleanup_c.push_str(c);
        }
        if ret_ty == Ty::Unit {
            if !b_val.is_empty() && b_val != "0" {
                def.push_str(&format!("    (void)({});\n", b_val));
            }
            def.push_str(&cleanup_c);
            if !deferred { def.push_str("    return 0;\n"); }
        } else {
            let final_v = self.coerce_ret(b_val, &b_ty, &ret_ty);
            if cleanup_c.is_empty() {
                def.push_str(&format!("    return {};\n", final_v));
            } else {
                def.push_str(&format!("    {} __clr = {};\n{}    return __clr;\n", ret_c, final_v, self.protect_result(&ret_ty, "__clr", cleanup_c)));
            }
        }
        def.push_str("}\n\n");
        self.lifted_defs.push_str(&def);
        self.needs_stack_probe = outer_probe || deferred || managed_env;

        if deferred {
            let slot = format!("{cl_name}_slot");
            pre.push_str(&format!("KeelCleanupNode *{slot} = keel_cleanup_register({cl_name}, {env_arg}, true);\n"));
            return Ok((pre, slot, Ty::Unit));
        }
        Ok((
            pre,
            format!("((KeelClosure){{ .fn = (void *){}, .env = {}, .managed_env = {} }})", cl_name, env_arg, managed_env),
            Ty::Fn(param_tys, Box::new(ret_ty)),
        ))
    }

    fn emit_closure_call(
        &mut self,
        pre_callee: String,
        callee_c: String,
        param_tys: &[Ty],
        ret_ty: &Ty,
        args: &[CallArg],
        line: usize,
        owned_callee: bool,
    ) -> Result<(String, String, Ty), String> {
        let cv = format!("__cv_{}", self.next_tmp());
        let mut pre = format!("{}KeelClosure {} = {};\n", pre_callee, cv, callee_c);
        let mut arg_cs = vec![format!("{}.env", cv)];
        let mut ptypes = vec!["void *".to_string()];
        for (i, a) in args.iter().enumerate() {
            let exp = param_tys.get(i);
            let (pa, ac, at) = self.emit_expr(&a.value, exp)?;
            if let Some(e) = exp {
                self.check_nominal_compat(e, &at, line)?;
            }
            pre.push_str(&pa);
            let pty = exp.cloned().unwrap_or(at.clone());
            let coerced = self.coerce_ret(ac, &at, &pty);
            ptypes.push(self.c_type(&pty));
            arg_cs.push(coerced);
        }
        let ret_c = self.c_type(ret_ty);
        let call_expr = format!(
            "(({} (*)({}))({}.fn))({})",
            ret_c,
            ptypes.join(", "),
            cv,
            arg_cs.join(", ")
        );
        if owned_callee {
            let value = format!("__closure_ret_{}", self.next_tmp());
            pre.push_str(&format!("{} {} = {};\nkeel_closure_release({});\n", ret_c, value, call_expr, cv));
            return Ok((pre, value, ret_ty.clone()));
        }
        Ok((pre, call_expr, ret_ty.clone()))
    }

    fn unify_type_expr(
        &self,
        pat: &TypeExpr,
        actual: &Ty,
        type_params: &[String],
        bindings: &mut HashMap<String, Ty>,
    ) {
        if *actual == Ty::Unknown {
            return;
        }
        match pat {
            TypeExpr::Named(n, args) => {
                if args.is_empty() && type_params.iter().any(|tp| tp == n) {
                    bindings.entry(n.clone()).or_insert_with(|| actual.clone());
                    return;
                }
                match (n.as_str(), actual) {
                    ("List", Ty::List(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("Map", Ty::Map(a, int)) => {
                        if args.len() >= 2 {
                            self.unify_type_expr(&args[0], &Self::map_key_type(*int), type_params, bindings);
                            self.unify_type_expr(&args[1], a, type_params, bindings);
                        } else if args.len() == 1 {
                            self.unify_type_expr(&args[0], a, type_params, bindings);
                        }
                    }
                    ("Set", Ty::Set(int)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], &Self::map_key_type(*int), type_params, bindings);
                    }
                    ("Option", Ty::Option(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("Box", Ty::Boxed(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("Own", Ty::Own(a)) | ("Weak", Ty::Weak(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("Shared", Ty::Shared(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("Vec", Ty::Vec(a)) | ("HeapSet", Ty::HeapSet(a)) if !args.is_empty() => {
                        self.unify_type_expr(&args[0], a, type_params, bindings);
                    }
                    ("HeapMap", Ty::HeapMap(a, _)) if !args.is_empty() => {
                        self.unify_type_expr(args.last().unwrap(), a, type_params, bindings);
                    }
                    _ => {}
                }
            }
            TypeExpr::Option(p) => {
                if let Ty::Option(a) = actual {
                    self.unify_type_expr(p, a, type_params, bindings);
                }
            }
            TypeExpr::Result(p, _) => {
                if let Ty::Result(a) = actual {
                    self.unify_type_expr(p, a, type_params, bindings);
                }
            }
            TypeExpr::Tuple(ps) => {
                if let Ty::Tuple(as_) = actual {
                    for (p, a) in ps.iter().zip(as_.iter()) {
                        self.unify_type_expr(p, a, type_params, bindings);
                    }
                }
            }
            TypeExpr::Fn(ps, r) => {
                if let Ty::Fn(aps, ar) = actual {
                    for (p, a) in ps.iter().zip(aps.iter()) {
                        self.unify_type_expr(p, a, type_params, bindings);
                    }
                    self.unify_type_expr(r, ar, type_params, bindings);
                }
            }
            TypeExpr::Unit => {}
        }
    }

    fn resolve_type_partial(&self, mod_idx: usize, te: &TypeExpr, type_params: &[String], bindings: &HashMap<String, Ty>) -> Ty {
        match te {
            TypeExpr::Unit => Ty::Unit,
            TypeExpr::Option(inner) => Ty::Option(Box::new(self.resolve_type_partial(mod_idx, inner, type_params, bindings))),
            TypeExpr::Result(inner, _) => Ty::Result(Box::new(self.resolve_type_partial(mod_idx, inner, type_params, bindings))),
            TypeExpr::Tuple(elems) => Ty::Tuple(
                elems.iter().map(|e| self.resolve_type_partial(mod_idx, e, type_params, bindings)).collect()
            ),
            TypeExpr::Fn(ps, r) => Ty::Fn(
                ps.iter().map(|p| self.resolve_type_partial(mod_idx, p, type_params, bindings)).collect(),
                Box::new(self.resolve_type_partial(mod_idx, r, type_params, bindings)),
            ),
            TypeExpr::Named(n, args) => {
                if args.is_empty() && type_params.iter().any(|tp| tp == n) {
                    return bindings.get(n).cloned().unwrap_or(Ty::Unknown);
                }
                match n.as_str() {
                    n if Protection::from_name(n).is_some() => Ty::Protected(Protection::from_name(n).unwrap(), Box::new(args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown))),
                    "List" => Ty::List(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Map" => {
                        let key = if args.len() > 1 {
                            self.resolve_type_partial(mod_idx, &args[0], type_params, bindings)
                        } else { Ty::Str };
                        let value = args.last().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown);
                        if key == Ty::Unknown || value == Ty::Unknown { Ty::Unknown }
                        else { Ty::Map(Box::new(value), key == Ty::Int) }
                    }
                    "Set" => match args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)) {
                        Some(Ty::Unknown) => Ty::Unknown,
                        key => Ty::Set(key == Some(Ty::Int)),
                    },
                    "Option" => Ty::Option(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Box" => Ty::Boxed(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Own" => Ty::Own(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Weak" => Ty::Weak(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Shared" => Ty::Shared(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "Vec" => Ty::Vec(Box::new(
                        args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown)
                    )),
                    "HeapMap" => Ty::HeapMap(Box::new(
                        args.last().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Unknown),
                    ), args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings) == Ty::Int).unwrap_or(false)),
                    "HeapSet" => Ty::HeapSet(Box::new(args.first().map(|a| self.resolve_type_partial(mod_idx, a, type_params, bindings)).unwrap_or(Ty::Str))),
                    _ => self.resolve_type(mod_idx, te),
                }
            }
        }
    }

    fn emit_generic_call(
        &mut self,
        base_cn: &str,
        gen_mod: usize,
        fdecl: &FnDecl,
        args: &[CallArg],
        expected: Option<&Ty>,
        line: usize,
    ) -> Result<(String, String, Ty), String> {
        let mut bindings: HashMap<String, Ty> = HashMap::new();
        if let Some(exp) = expected {
            if !fdecl.err_union.is_empty() {
                if let Ty::Result(inner) = exp {
                    self.unify_type_expr(&fdecl.ret_ty, inner, &fdecl.type_params, &mut bindings);
                }
            } else {
                self.unify_type_expr(&fdecl.ret_ty, exp, &fdecl.type_params, &mut bindings);
            }
        }

        let mut emitted: Vec<Option<(String, String, Ty)>> = vec![None; args.len()];
        // Pass A: emit all non-lambda arguments and unify with parameter types
        for (i, a) in args.iter().enumerate() {
            if matches!(a.value, Expr::Lambda { .. }) {
                continue;
            }
            let partial_hint = fdecl.params.get(i).map(|p| {
                self.resolve_type_partial(gen_mod, &p.ty, &fdecl.type_params, &bindings)
            });
            let hint_opt = partial_hint.filter(|t| *t != Ty::Unknown);
            let (pa, ac, at) = self.emit_expr(&a.value, hint_opt.as_ref())?;
            if let Some(p) = fdecl.params.get(i) {
                self.unify_type_expr(&p.ty, &at, &fdecl.type_params, &mut bindings);
            }
            emitted[i] = Some((pa, ac, at));
        }
        // Pass B: emit lambda arguments using bound type parameters
        for (i, a) in args.iter().enumerate() {
            if emitted[i].is_some() {
                continue;
            }
            let partial_hint = fdecl.params.get(i).map(|p| {
                self.resolve_type_partial(gen_mod, &p.ty, &fdecl.type_params, &bindings)
            });
            let (pa, ac, at) = self.emit_expr(&a.value, partial_hint.as_ref())?;
            if let Some(p) = fdecl.params.get(i) {
                self.unify_type_expr(&p.ty, &at, &fdecl.type_params, &mut bindings);
            }
            emitted[i] = Some((pa, ac, at));
        }

        // Fill any remaining unbound type params with Ty::Int
        for tp in &fdecl.type_params {
            bindings.entry(tp.clone()).or_insert(Ty::Int);
        }

        // Build mangled specialized C name
        let suffix: Vec<String> = fdecl
            .type_params
            .iter()
            .map(|tp| self.mangle_ty(&bindings[tp]))
            .collect();
        let spec_cn = format!("{}__G_{}", base_cn, suffix.join("__"));

        // Resolve specialized signature under (gen_mod, bindings)
        let saved_env = std::mem::replace(&mut self.type_env, bindings.clone());
        let saved_mod = std::mem::replace(&mut self.cur_mod, gen_mod);
        let params: Vec<(String, Ty, bool, bool)> = fdecl
            .params
            .iter()
            .map(|p| (p.name.clone(), self.resolve_type(gen_mod, &p.ty), p.is_mut, p.is_inout))
            .collect();
        let is_fallible = !fdecl.err_union.is_empty();
        let mut ret = self.resolve_type(gen_mod, &fdecl.ret_ty);
        if is_fallible {
            ret = Ty::Result(Box::new(ret));
        }
        let spec_sig = FnSig {
            c_name: spec_cn.clone(),
            params,
            ret: ret.clone(),
            is_fallible,
            is_extern: false,
            is_unsafe: fdecl.attrs.iter().any(|a| a.name == "unsafe"),
        };

        // Monomorphize function body once per concrete type instantiation
        if self.monomorphized.insert(spec_cn.clone()) {
            let saved_scopes = std::mem::take(&mut self.scopes);
            let saved_moved = std::mem::take(&mut self.moved);
            let saved_loans = std::mem::take(&mut self.string_loans);
            let saved_loan_exprs = std::mem::take(&mut self.string_loan_exprs);
            let saved_cleanups = std::mem::take(&mut self.cleanup_scopes);
            let saved_ret = std::mem::replace(&mut self.cur_fn_ret, spec_sig.ret.clone());
            let saved_fall = std::mem::replace(&mut self.cur_fn_fallible, spec_sig.is_fallible);
            let saved_unsafe = self.unsafe_context;
            let saved_heap_receiver = self.heap_receiver;
            let saved_inout_persist = std::mem::take(&mut self.inout_persist);

            let fn_res = self.emit_fn(&spec_sig, &fdecl.body);

            self.scopes = saved_scopes;
            self.moved = saved_moved;
            self.string_loans = saved_loans;
            self.string_loan_exprs = saved_loan_exprs;
            self.cleanup_scopes = saved_cleanups;
            self.cur_fn_ret = saved_ret;
            self.cur_fn_fallible = saved_fall;
            self.unsafe_context = saved_unsafe;
            self.heap_receiver = saved_heap_receiver;
            self.inout_persist = saved_inout_persist;
            self.type_env = saved_env;
            self.cur_mod = saved_mod;

            let (proto, body_c) = fn_res?;
            self.lifted_decls.push_str(&proto);
            self.lifted_defs.push_str(&body_c);
        } else {
            self.type_env = saved_env;
            self.cur_mod = saved_mod;
        }

        self.check_unsafe_call(&spec_sig, line)?;
        let mut pre = String::new();
        let mut c_args = Vec::new();
        for (i, item) in emitted.into_iter().enumerate() {
            let (pa, ac, at) = item.unwrap();
            pre.push_str(&pa);
            if let Some((_, pty, _, _)) = spec_sig.params.get(i) {
                self.check_nominal_compat(pty, &at, line)?;
                c_args.push(self.coerce_ret(ac, &at, pty));
            } else {
                c_args.push(ac);
            }
        }
        Ok((pre, format!("{}({})", spec_cn, c_args.join(", ")), spec_sig.ret))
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
                        self.emit_owned_expr(&a.value, inner_hint.as_ref())?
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
                        Some(Ty::Option(i)) if **i != Ty::Unknown => Some((**i).clone()),
                        Some(Ty::Result(r)) => match r.as_ref() {
                            Ty::Option(i) if **i != Ty::Unknown => Some((**i).clone()),
                            _ => None,
                        },
                        _ => None,
                    };
                    let (pa, ac, at) = self.emit_owned_expr(&args[0].value, inner_hint.as_ref())?;
                    let target_inner = inner_hint.unwrap_or(at.clone());
                    let opt_ty = Ty::Option(Box::new(target_inner.clone()));
                    let ac_c = self.coerce_ret(ac, &at, &target_inner);
                    return Ok((
                        pa,
                        self.option_some(&ac_c, &target_inner),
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
                    let rhs_exp = if matches!(t1, Ty::Int | Ty::Byte | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Float) { None } else { Some(&t1) };
                    let (p2, c2, t2) = self.emit_expr(&args[1].value, rhs_exp)?;
                    self.check_nominal_compat(&t1, &t2, line)?;
                    let eff_t1 = match &t1 {
                        Ty::Newtype(cn) => self.newtype_base(cn),
                        other => other.clone(),
                    };
                    let eff_t2 = match &t2 {
                        Ty::Newtype(cn) => self.newtype_base(cn),
                        other => other.clone(),
                    };
                    let cond = if eff_t1 == Ty::Str || eff_t1 == Ty::Bytes {
                        format!("keel_str_eq({}, {})", c1, c2)
                    } else if eff_t1 == Ty::U64 && eff_t2 == Ty::Int {
                        format!("(keel_cmp_u64_i64((uint64_t)({}), (int64_t)({})) == 0)", c1, c2)
                    } else if eff_t1 == Ty::Int && eff_t2 == Ty::U64 {
                        format!("(keel_cmp_i64_u64((int64_t)({}), (uint64_t)({})) == 0)", c1, c2)
                    } else if self.is_unit_enum(&eff_t1) && eff_t1 == eff_t2 {
                        format!("(({}).tag == ({}).tag)", c1, c2)
                    } else {
                        format!("(({}) == ({}))", c1, c2)
                    };
                    let s1 = self.val_to_str_expr(&c1, &t1);
                    let s2 = self.val_to_str_expr(&c2, &t2);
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

            // Local variable holding a closure: cb(args...)
            if let Some(lv) = self.lookup_var(name) {
                if let Ty::Fn(ps, ret) = lv.ty.clone() {
                    let callee_c = if lv.is_ptr { format!("(*{})", lv.c_name) } else { lv.c_name };
                    return self.emit_closure_call(String::new(), callee_c, &ps, &ret, args, line, false);
                }
            }

            // Nominal newtype constructor: DocId(expr)
            if let Some((cn, TypeKind::Newtype)) = self.type_lookup.get(&(self.cur_mod, name.clone())).cloned() {
                let base = self.newtype_base(&cn);
                let (pa, ac, at) = self.emit_expr(&args[0].value, Some(&base))?;
                let coerced = self.coerce_ret(ac, &at, &base);
                return Ok((pa, coerced, Ty::Newtype(cn)));
            }

            // Local/imported function call (generic or direct)
            if let Some(fn_cn) = self.fn_lookup.get(&(self.cur_mod, name.clone())).cloned() {
                if let Some((gen_mod, fdecl)) = self.generic_fns.get(&fn_cn).cloned() {
                    return self.emit_generic_call(&fn_cn, gen_mod, &fdecl, args, expected, line);
                }
                if let Some(sig) = self.fns.get(&fn_cn).cloned() {
                    return self.emit_direct_call(&sig, args, line);
                }
            }
        }

        // 2. Method / static / module / enum / capability call: obj.method(args)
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
                            self.track_list(format!("keel_list_new((int32_t)sizeof({}), 8)", ect), &ety),
                            Ty::List(Box::new(ety)),
                        ));
                    }
                    ("List", "with_cap") => {
                        let ety = match expected {
                            Some(Ty::List(e)) => (**e).clone(),
                            _ => Ty::Int,
                        };
                        let ect = self.c_type(&ety);
                        let (pa, ac, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        return Ok((
                            pa,
                            self.track_list(format!("keel_list_new((int32_t)sizeof({}), {})", ect, ac), &ety),
                            Ty::List(Box::new(ety)),
                        ));
                    }
                    ("List", "filled") => {
                        let elem_hint = match expected {
                            Some(Ty::List(e)) => Some((**e).clone()),
                            _ => None,
                        };
                        let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        let (p2, c2, t2) = self.emit_expr(&args[1].value, elem_hint.as_ref())?;
                        let ety = elem_hint.unwrap_or(t2.clone());
                        let ect = self.c_type(&ety);
                        let coerced = self.coerce_ret(c2, &t2, &ety);
                        let fv = format!("__fill_{}", self.next_tmp());
                        let mut pre = format!("{}{}{} {} = {};\n", p1, p2, ect, fv, coerced);
                        let alloc = self.track_list(format!("keel_list_filled((int32_t)sizeof({}), {}, &{})", ect, c1, fv), &ety);
                        if self.ownership_kinds(&ety).1 { return Err("cannot fill List with an affine value".to_string()); }
                        if self.has_ownership(&ety) && !self.expr_is_borrow(&args[1].value) {
                            let out = format!("__fill_list_{}", self.next_tmp());
                            let drop = self.ownership_code(&fv, &ety, "drop");
                            pre.push_str(&format!("KeelList {} = {};\n{}", out, alloc, drop));
                            return Ok((pre, out, Ty::List(Box::new(ety))));
                        }
                        return Ok((pre, alloc, Ty::List(Box::new(ety))));
                    }
                    ("Map", "new") => {
                        let (vty, int) = match expected {
                            Some(Ty::Map(v, int)) => ((**v).clone(), *int),
                            _ => (Ty::Str, false),
                        };
                        let prefix = Self::map_prefix(int);
                        let alloc = format!("{}new(16)", prefix);
                        let alloc = if self.has_ownership(&vty) { format!("{}own_values({})", prefix, alloc) } else { alloc };
                        return Ok((String::new(), alloc, Ty::Map(Box::new(vty), int)));
                    }
                    ("Set", "new") => {
                        let int = matches!(expected, Some(Ty::Set(true)));
                        return Ok((String::new(), format!("{}new(16)", Self::map_prefix(int)), Ty::Set(int)));
                    }
                    ("Buf", "new") => {
                        return Ok((String::new(), "keel_buf_new(128)".to_string(), Ty::Buf));
                    }
                    ("Box", "new") => {
                        let (pa, ac, at) = self.emit_expr(&args[0].value, None)?;
                        if self.ownership_kinds_in(&at, &mut HashSet::new(), false).0 {
                            return Err("Box cannot contain a managed value; use Own instead".to_string());
                        }
                        let ct = self.c_type(&at);
                        let bv = format!("__box_{}", self.next_tmp());
                        let pre = format!(
                            "{}{} *{} = ({} *)keel_alloc(sizeof({}));\n*{} = {};\n",
                            pa, ct, bv, ct, ct, bv, ac
                        );
                        return Ok((pre, bv, Ty::Boxed(Box::new(at))));
                    }
                    ("Mutex" | "RwLock" | "Frozen", "new") => {
                        if args.len() != 1 { return Err(format!("{}.new expects a value", base)); }
                        let kind = Protection::from_name(base).unwrap();
                        let hint = match expected { Some(Ty::Protected(k, t)) if *k == kind => Some(t.as_ref()), _ => None };
                        let (mut pre, value, ty) = self.emit_owned_expr(&args[0].value, hint)?;
                        let result_ty = Ty::Protected(kind, Box::new(ty.clone()));
                        self.check_wrapper(&result_ty)?;
                        if kind != Protection::Frozen { self.check_persisted_transfer(&args[0].value, &ty)?; }
                        let ct = self.c_type(&ty);
                        let tmp = format!("__protected_{}", self.next_tmp());
                        let source = format!("__source_{}", self.next_tmp());
                        pre.push_str(&format!("{} {} = {};\n", ct, source, value));
                        pre.push_str(&self.mark_moved_any(&args[0].value));
                        if kind == Protection::Frozen {
                            let hook = self.ownership_hook(&ty, "snapshot_drop");
                            pre.push_str(&format!("{} *{} = keel_shared_alloc_drop(sizeof({}), {});\n*{} = {};\n", ct, tmp, ct, hook, tmp, source));
                            pre.push_str(&self.snapshot_code(&format!("(*{})", tmp), &ty, "freeze"));
                            pre.push_str(&self.ownership_code(&source, &ty, "drop"));
                        } else {
                            let hook = self.ownership_hook(&ty, "heap_drop");
                            pre.push_str(&format!("KeelProtect *{} = keel_protect_new({}, sizeof({}), {});\n*({} *)keel_protect_value({}) = {};\n", tmp, kind == Protection::RwLock, ct, hook, ct, tmp, source));
                            pre.push_str(&self.ownership_code(&format!("(*({} *)keel_protect_value({}))", ct, tmp), &ty, "persist"));
                        }
                        return Ok((pre, tmp, result_ty));
                    }
                    ("Shared" | "Own", "new") => {
                        if args.len() != 1 { return Err(format!("{}.new expects a value", base)); }
                        let hint = match expected {
                            Some(Ty::Shared(t) | Ty::Own(t)) => Some(t.as_ref()),
                            _ => None,
                        };
                        let (mut pa, ac, at) = self.emit_owned_expr(&args[0].value, hint)?;
                        self.check_persisted_transfer(&args[0].value, &at)?;
                        if base == "Shared" { self.check_wrapper(&Ty::Shared(Box::new(at.clone())))?; }
                        else if !self.heap_can_own(&at) { return Err(format!("{} cannot own nested arena storage", base)); }
                        pa.push_str(&self.mark_moved_any(&args[0].value));
                        let ct = self.c_type(&at);
                        let sv = format!("__heap_{}", self.next_tmp());
                        let alloc = if base == "Shared" {
                            let hook = self.ownership_hook(&at, "heap_drop");
                            format!("keel_shared_alloc_drop(sizeof({}), {})", ct, hook)
                        } else {
                            format!("calloc(1, sizeof({}))", ct)
                        };
                        let persist = self.ownership_code(&format!("(*{})", sv), &at, "persist");
                        let pre = format!("{}{} *{} = {};\nif (!{}) abort();\n*{} = {};\n{}", pa, ct, sv, alloc, sv, sv, ac, persist);
                        let ty = if base == "Shared" { Ty::Shared(Box::new(at)) } else { Ty::Own(Box::new(at)) };
                        return Ok((pre, sv, ty));
                    }
                    ("SharedVec" | "SharedMap" | "SharedIntMap" | "SharedSet", _) =>
                        return Err(format!("{} has been replaced by Vec, HeapMap, or HeapSet", base)),
                    ("Shared" | "Own" | "Weak" | "Vec" | "HeapMap" | "HeapSet", "null" | "from_handle") =>
                        return Err(format!("{}.{} is unavailable; use Option for absence", base, field)),
                    ("Vec", "new" | "with_cap" | "filled") => {
                        let arity = match field.as_str() { "new" => 0, "filled" => 2, _ => 1 };
                        if args.len() != arity { return Err(format!("Vec.{} expects {} argument(s)", field, arity)); }
                        let hint = match expected { Some(Ty::Vec(t)) => Some(t.as_ref()), _ => None };
                        let mut pre = String::new();
                        let count = if field != "new" {
                            let (p, c, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                            pre.push_str(&p);
                            Some(c)
                        } else { None };
                        let item = if field == "filled" {
                            let (p, c, t) = self.emit_expr(&args[1].value, hint)?;
                            pre.push_str(&p);
                            Some((c, t))
                        } else { None };
                        let inner = hint.cloned().or_else(|| item.as_ref().map(|(_, t)| t.clone())).unwrap_or(Ty::Int);
                        let item = item.map(|(v, vt)| (self.coerce_ret(v, &vt, &inner), inner.clone()));
                        if field == "filled" { self.check_heap_element(&inner)?; }
                        let ty = Ty::Vec(Box::new(inner.clone()));
                        let string = matches!(inner, Ty::Str | Ty::Bytes);
                        let prefix = if string { "strvec" } else { "intvec" };
                        if let (Some(n), Some((v, _))) = (&count, &item) {
                            if !string && (self.has_ownership(&inner) || self.heap_element_boxed(&inner)) {
                                if self.ownership_kinds(&inner).1 { return Err("cannot fill Vec with an affine value".to_string()); }
                                let ct = self.c_type(&inner);
                                let len = format!("__fill_n_{}", self.next_tmp());
                                let vname = format!("__fill_v_{}", self.next_tmp());
                                let tmp = format!("__fill_{}", self.next_tmp());
                                let ix = format!("__fill_i_{}", self.next_tmp());
                                let alloc = format!("keel_{}_new_cap({})", prefix, len);
                                let ctor = self.heap_element_track(&alloc, prefix, &inner);
                                pre.push_str(&format!("int64_t {} = {};\n{} {} = {};\nint64_t {} = {};\nfor (int64_t {} = 0; {} < {}; ++{}) {{\n", len, n, ct, vname, v, tmp, ctor, ix, ix, len, ix));
                                pre.push_str(&self.ownership_code(&vname, &inner, "retain"));
                                let packed = self.heap_element_pack(&mut pre, &vname, &inner);
                                pre.push_str(&format!("keel_intvec_push({}, {});\n}}\n", tmp, packed));
                                if !self.expr_is_borrow(&args[1].value) {
                                    pre.push_str(&self.ownership_code(&vname, &inner, "drop"));
                                }
                                return Ok((pre, tmp, ty));
                            }
                        }
                        let alloc = match (&count, &item) {
                            (Some(n), Some((v, _))) if string => format!("keel_strvec_filled({}, {})", n, v),
                            (Some(n), Some((v, _))) if !self.has_ownership(&inner) && !self.heap_element_boxed(&inner) =>
                                format!("keel_intvec_filled({}, {})", n, self.pack_shared_i64(v, &inner)),
                            (Some(n), _) => format!("keel_{}_new_cap({})", prefix, n),
                            _ => format!("keel_{}_new()", prefix),
                        };
                        let ctor = if string { alloc } else { self.heap_element_track(&alloc, prefix, &inner) };
                        return Ok((pre, ctor, ty));
                    }
                    ("HeapMap", "new") => {
                        let (inner, int) = match expected {
                            Some(Ty::HeapMap(t, int)) => ((**t).clone(), *int),
                            _ => (Ty::Int, false),
                        };
                        let kind = if int { "hintmap" } else { "strmap" };
                        let alloc = format!("keel_{}_new()", kind);
                        let ctor = if matches!(inner, Ty::Str | Ty::Bytes) { alloc } else { self.heap_element_track(&alloc, kind, &inner) };
                        return Ok((String::new(), ctor, Ty::HeapMap(Box::new(inner), int)));
                    }
                    ("U128", "zero") => {
                        if !args.is_empty() { return Err("U128.zero expects 0 arguments".into()); }
                        return Ok((String::new(), "((KeelU128)0)".to_string(), Ty::U128));
                    }
                    ("U128", "max") => {
                        if !args.is_empty() { return Err("U128.max expects 0 arguments".into()); }
                        return Ok((String::new(), "(~(KeelU128)0)".to_string(), Ty::U128));
                    }
                    ("U128", "from_int") => {
                        if args.len() != 1 { return Err("U128.from_int expects 1 argument".into()); }
                        let (p0, c0, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        return Ok((p0, format!("((KeelU128)(uint64_t)({}))", c0), Ty::U128));
                    }
                    ("U128", "from_parts") => {
                        if args.len() != 2 { return Err("U128.from_parts expects 2 arguments (lo, hi)".into()); }
                        let (p0, c0, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        let (p1, c1, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                        return Ok((format!("{}{}", p0, p1), format!("keel_u128_from_parts({}, {})", c0, c1), Ty::U128));
                    }
                    ("HeapSet", "new") => {
                        if !args.is_empty() { return Err("HeapSet.new expects no arguments".to_string()); }
                        let hint = match expected { Some(Ty::Option(t)) => Some(t.as_ref()), other => other };
                        let inner = match hint { Some(Ty::HeapSet(t)) => (**t).clone(), _ => Ty::Str };
                        let kind = Self::heap_set_key_kind(&inner)?;
                        let ctor = format!("keel_{}_new()", kind);
                        let ctor = if Self::heap_set_managed_key(&inner) { self.heap_element_track(&ctor, kind, &inner) } else { ctor };
                        return Ok((String::new(), ctor, Ty::HeapSet(Box::new(inner))));
                    }
                    _ => {}
                }

                // Typed capability call: CapName.get() / CapName.has()
                if self.lookup_var(base).is_none() {
                    if let Some(cap) = self.resolve_cap(self.cur_mod, base) {
                        return self.emit_cap_read(&cap, field, line);
                    }
                }

                // Module function call or newtype ctor: mod.fn(...) / mod.DocId(...)
                if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, base.clone())) {
                    if let Some((cn, TypeKind::Newtype)) = self.type_lookup.get(&(target_mod, field.clone())).cloned() {
                        let base_ty = self.newtype_base(&cn);
                        let (pa, ac, at) = self.emit_expr(&args[0].value, Some(&base_ty))?;
                        let coerced = self.coerce_ret(ac, &at, &base_ty);
                        return Ok((pa, coerced, Ty::Newtype(cn)));
                    }
                    if let Some(fn_cn) = self.fn_lookup.get(&(target_mod, field.clone())).cloned() {
                        if let Some((gen_mod, fdecl)) = self.generic_fns.get(&fn_cn).cloned() {
                            return self.emit_generic_call(&fn_cn, gen_mod, &fdecl, args, expected, line);
                        }
                        if let Some(sig) = self.fns.get(&fn_cn).cloned() {
                            return self.emit_direct_call(&sig, args, line);
                        }
                    }
                }

                // Static method or enum constructor on local Type
                if let Some((tcn, kind)) = self.type_lookup.get(&(self.cur_mod, base.clone())).cloned() {
                    if kind == TypeKind::Enum {
                        if let Some(ei) = self.enums.get(&tcn).cloned() {
                            if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                return self.emit_enum_ctor(&ei, v, args);
                            }
                        }
                    }
                    if kind == TypeKind::Struct {
                        if let Some(res) = self.emit_packed_static_call(&tcn, field, args)? {
                            return Ok(res);
                        }
                    }
                    if let Some(sig) = self.methods.get(&(tcn.clone(), field.clone())).cloned() {
                        return self.emit_direct_call(&sig, args, line);
                    }
                }
            }

            // Qualified capability or Type static/enum call: mod.Cap.get() / mod.Type.method(...)
            if let Expr::Field { obj: m_obj, field: t_name, .. } = obj.as_ref() {
                if let Expr::Ident(m_alias, _) = m_obj.as_ref() {
                    if let Some(&target_mod) = self.mod_alias_lookup.get(&(self.cur_mod, m_alias.clone())) {
                        if let Some(fq) = self.cap_lookup.get(&(target_mod, t_name.clone())).cloned() {
                            if let Some(cap) = self.caps.get(&fq).cloned() {
                                return self.emit_cap_read(&cap, field, line);
                            }
                        }
                        if let Some((tcn, kind)) = self.type_lookup.get(&(target_mod, t_name.clone())).cloned() {
                            if kind == TypeKind::Enum {
                                if let Some(ei) = self.enums.get(&tcn).cloned() {
                                    if let Some(v) = ei.variants.iter().find(|v| v.name == *field) {
                                        return self.emit_enum_ctor(&ei, v, args);
                                    }
                                }
                            }
                            if kind == TypeKind::Struct {
                                if let Some(res) = self.emit_packed_static_call(&tcn, field, args)? {
                                    return Ok(res);
                                }
                            }
                            if let Some(sig) = self.methods.get(&(tcn.clone(), field.clone())).cloned() {
                                return self.emit_direct_call(&sig, args, line);
                            }
                        }
                    }
                }
            }

            // Instance method call or calling closure field on struct/tuple
            let (mut po, mut oc, mut ot) = self.emit_expr(obj, None)?;
            if field == "unlock" && matches!(ot, Ty::Protected(k, _) if k.guard()) {
                self.check_guard_resources(obj)?;
                if !args.is_empty() { return Err("unlock expects zero arguments".into()); }
                let (pre, value, _) = self.take_expression(obj, po, oc, ot)?;
                return Ok((format!("{}keel_protect_unlock({});\n", pre, value), "0".to_string(), Ty::Unit));
            }
            if Self::guard_resource(&ot) && matches!(field.as_str(), "commit" | "abort" | "close" | "rollback" | "finalize") {
                if let Expr::Ident(n, _) = obj.as_ref() {
                    if let Some(v) = self.lookup_var(n) { self.string_loans.remove(&v.c_name); }
                }
            }
            let protected = match &ot { Ty::Protected(k, _) if k.projects() => Some(*k), _ => None };
            let cleanup;
            (po, oc, cleanup) = self.stage_protected(obj, po, oc, &ot);
            if let Ty::Protected(k, inner) = &ot {
                if k.projects() && !(field == "get" && args.is_empty() || field == "set" && args.len() == 1 || field == "clone" && *k == Protection::Frozen) {
                    (po, oc, ot) = self.project_protected(po, oc, ot);
                } else if field == "get" && args.is_empty() && k.projects() {
                    let projection = self.project_protected(po, oc, ot);
                    return self.finish_protected(projection, &cleanup, true);
                } else if field == "set" && args.len() == 1 && matches!(k, Protection::MutexGuard | Protection::RwWriteGuard) {
                    let inner = (**inner).clone();
                    let ptr = self.protected_pointer(*k, &inner, &oc);
                    self.cleanup_scopes.push(CleanupScope { cleanups: vec![cleanup.clone()], is_loop: false });
                    let (p, value, ty) = self.emit_owned_expr(&args[0].value, Some(&inner))?;
                    self.cleanup_scopes.pop();
                    let ct = self.c_type(&inner);
                    let slot = format!("__locked_slot_{}", self.next_tmp());
                    let new = format!("__locked_new_{}", self.next_tmp());
                    let value = self.coerce_ret(value, &ty, &inner);
                    po.push_str(&format!("{} *{} = {};\n{}{} {} = {};\n", ct, slot, ptr, p, ct, new, value));
                    po.push_str(&self.mark_moved_any(&args[0].value));
                    po.push_str(&self.ownership_code(&new, &inner, "persist"));
                    po.push_str(&self.ownership_code(&format!("(*{})", slot), &inner, "heap_drop"));
                    self.check_persisted_transfer(&args[0].value, &inner)?;
                    self.invalidate_guard_views(obj);
                    po.push_str(&format!("*{} = {};\n", slot, new));
                    po.push_str(&cleanup);
                    return Ok((po, "0".into(), Ty::Unit));
                }
            }
            if matches!(ot, Ty::List(_) | Ty::Map(..)) && matches!(field.as_str(), "push" | "set") {
                if let Some(arg) = args.last() { self.bind_string_loan(obj, &arg.value)?; }
            }
            if matches!(ot, Ty::Map(_, false)) && field == "set" ||
                matches!(ot, Ty::Set(false)) && matches!(field.as_str(), "add" | "insert") {
                if let Some(arg) = args.first() { self.bind_string_loan(obj, &arg.value)?; }
            }
            let heap = if protected.is_some() || self.heap_place(obj) { "true" }
                else if self.heap_receiver && Self::place_root(obj) == Some("self") { "__heap_self" }
                else { "false" };
            if matches!(protected, Some(Protection::Frozen | Protection::RwReadGuard)) || self.readonly_receiver(obj) {
                let payload = match &ot {
                    Ty::Shared(t) | Ty::Protected(Protection::RwReadGuard | Protection::Frozen, t) => t.as_ref(),
                    other => other,
                };
                let mutates = match payload {
                    Ty::Struct(n) | Ty::Enum(n) | Ty::Newtype(n) => {
                        if let Some(sig) = self.methods.get(&(n.clone(), field.clone())) {
                            self.readonly_params.insert((sig.c_name.clone(), "self".into()));
                            Self::has_heap_receiver(sig)
                        } else { false }
                    }
                    Ty::List(_) | Ty::Map(..) | Ty::Set(_) | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) =>
                        matches!(field.as_str(), "push" | "pop" | "set" | "del" | "add" | "insert" | "clear" |
                            "sort_by" | "remove_val" | "remove_swap" | "remove" | "reserve" | "extend"),
                    _ => false,
                };
                if mutates { return Err(format!("line {}: .{}() mutates a read-only projection", line, field)); }
            }
            let obj_addr = obj.as_ref() as *const Expr as usize;
            if self.packed_field_exprs.contains(&obj_addr) || self.is_packed_field_place(obj) {
                if let Ty::Struct(n) = &ot {
                    if let Some(sig) = self.methods.get(&(n.clone(), field.clone())) {
                        if Self::has_heap_receiver(sig) {
                            return Err(format!("line {}: cannot call mut self method .{}() on a @packed struct field", line, field));
                        }
                    }
                }
            }
            // Check if field is a Ty::Fn on a struct or tuple
            let field_fn_ty: Option<(String, Vec<Ty>, Ty)> = match &ot {
                Ty::Struct(scn) => self.structs.get(scn).and_then(|s| {
                    s.fields.iter().find(|(n, _, _, _)| n == field).and_then(|(_, t, _, _)| {
                        if let Ty::Fn(ps, r) = t {
                            Some((format!("({}).{}", oc, field), ps.clone(), (**r).clone()))
                        } else {
                            None
                        }
                    })
                }),
                Ty::Tuple(elems) => field.parse::<usize>().ok().and_then(|idx| {
                    if let Some(Ty::Fn(ps, r)) = elems.get(idx) {
                        Some((format!("({}).f{}", oc, idx), ps.clone(), (**r).clone()))
                    } else {
                        None
                    }
                }),
                _ => None,
            };
            if let Some((fexpr, ps, r)) = field_fn_ty {
                return self.emit_closure_call(po, fexpr, &ps, &r, args, line, false);
            }
            if field == "unwrap" && self.owns_unwrap_receiver(obj) {
                let (pre, value, ty) = self.take_expression(obj, po, oc, ot)?;
                return self.emit_method_call(pre, value, ty, field, args, expected, line, heap);
            }
            let is_read = matches!(field.as_str(), "get" | "get_or" | "get_copy" | "keys" | "values" | "to_list");
            if protected.is_some() || self.protected_origin(obj) {
                self.cleanup_scopes.push(CleanupScope { cleanups: vec![cleanup.clone()], is_loop: false });
                let result = self.emit_method_call(po, oc, ot, field, args, expected, line, heap)?;
                self.cleanup_scopes.pop();
                let copy = is_read && (!self.ownership_kinds(&result.2).1 || !cleanup.is_empty());
                return self.finish_protected(result, &cleanup, copy);
            }
            if self.has_ownership(&ot) && !self.expr_is_borrow(obj) &&
                !matches!(field.as_str(), "unwrap" | "unwrap_or") {
                let ct = self.c_type(&ot);
                let temp = format!("__receiver_{}", self.next_tmp());
                let drop = self.ownership_code(&temp, &ot, "drop");
                let recv = format!("{}{} {} = {};\n", po, ct, temp, oc);
                let (mut pre, code, ty) = self.emit_method_call(recv, temp, ot, field, args, expected, line, heap)?;
                if code == "0" {
                    pre.push_str(&drop);
                    return Ok((pre, code, ty));
                }
                let rct = self.c_type(&ty);
                let result = format!("__method_{}", self.next_tmp());
                let mut value = code;
                if is_read && self.ownership_kinds(&ty).1 {
                    return Err("cannot borrow an affine value from a temporary owner".to_string());
                }
                if is_read && matches!(ty, Ty::Str | Ty::Bytes) {
                    value = format!("keel_str_copy({})", value);
                }
                pre.push_str(&format!("{} {} = {};\n", rct, result, value));
                if is_read { pre.push_str(&self.ownership_code(&result, &ty, "retain")); }
                pre.push_str(&drop);
                return Ok((pre, result, ty));
            }
            return self.emit_method_call(po, oc, ot, field, args, expected, line, heap);
        }

        // General fallback: calling any expression yielding Ty::Fn (e.g., (get_cb())(x))
        let (pc, cc, ct) = self.emit_expr(callee, None)?;
        if let Ty::Fn(ps, ret) = ct {
            return self.emit_closure_call(pc, cc, &ps, &ret, args, line, !self.expr_is_borrow(callee));
        }

        Err(format!(
            "{}:{}: unsupported call target {:?}",
            self.prog.modules[self.cur_mod].file.path, line, callee
        ))
    }

    fn emit_cap_read(
        &mut self,
        cap: &CapInfo,
        method: &str,
        line: usize,
    ) -> Result<(String, String, Ty), String> {
        match method {
            "has" => Ok((String::new(), format!("keel_cap_has({})", cap.id), Ty::Bool)),
            "get" => {
                let cname = escape_c_str(&cap.display_name);
                let raw = format!("keel_cap_get_checked({}, \"{}\")", cap.id, cname);
                let expr = match &cap.ty {
                    Ty::Int | Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) | Ty::Unit => raw,
                    Ty::Bool => format!("({} != 0)", raw),
                    Ty::Byte => format!("((uint8_t){})", raw),
                    Ty::U16 => format!("((uint16_t){})", raw),
                    Ty::U32 => format!("((uint32_t){})", raw),
                    Ty::U64 => format!("((uint64_t){})", raw),
                    Ty::Float => format!("keel_bits_to_float({})", raw),
                    Ty::Shared(_) | Ty::Own(_) | Ty::Weak(_) | Ty::Boxed(_) => {
                        let ct = self.c_type(&cap.ty);
                        format!("(({})(intptr_t){})", ct, raw)
                    }
                    _ => {
                        let ct = self.c_type(&cap.ty);
                        format!("(*({} *)(intptr_t){})", ct, raw)
                    }
                };
                Ok((String::new(), expr, cap.ty.clone()))
            }
            _ => Err(format!(
                "{}:{}: unknown capability method '{}.{}' (expected 'get' or 'has')",
                self.prog.modules[self.cur_mod].file.path, line, cap.display_name, method
            )),
        }
    }

    fn emit_enum_ctor(
        &mut self,
        ei: &EnumInfo,
        v: &EnumVariantInfo,
        args: &[CallArg],
    ) -> Result<(String, String, Ty), String> {
        let ev = format!("__en_{}", self.next_tmp());
        let mut pre = format!("{} {};\nmemset(&{}, 0, sizeof({}));\n{}.tag = {};\n", ei.c_name, ev, ev, ev, ev, v.tag);
        self.begin_call();
        let mut transfers = String::new();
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
            let (pa, ac, at) = self.emit_owned_expr(&a.value, Some(&fty))?;
            pre.push_str(&pa);
            let coerced = self.coerce_ret(ac, &at, &fty);
            let place = format!("{ev}.data.v_{}.{fname}", v.name);
            pre.push_str(&format!("{place} = {coerced};\n"));
            if i + 1 < args.len() { self.stage_field(&mut pre, &mut transfers, &fty, &place); }
        }
        self.cleanup_scopes.pop();
        pre.push_str(&transfers);
        Ok((pre, ev, Ty::Enum(ei.c_name.clone())))
    }

    fn check_unsafe_call(&self, sig: &FnSig, line: usize) -> Result<(), String> {
        if sig.is_unsafe && !self.unsafe_context {
            return Err(format!(
                "{}:{}: call to @unsafe function '{}' requires unsafe block",
                self.prog.modules[self.cur_mod].file.path, line, sig.c_name
            ));
        }
        Ok(())
    }

    fn simple_arg(expr: &Expr) -> bool {
        match expr {
            Expr::Ident(..) | Expr::Int(_) | Expr::Bool(_) | Expr::Float(_) |
            Expr::Str(_) | Expr::Unit => true,
            Expr::Field { obj, .. } | Expr::Inout { expr: obj, .. } => Self::simple_arg(obj),
            Expr::Index { obj, idx, .. } | Expr::Binary { left: obj, right: idx, .. } =>
                Self::simple_arg(obj) && Self::simple_arg(idx),
            _ => false,
        }
    }

    fn call_may_invalidate(params: &[(String, Ty, bool, bool)], args: &[CallArg]) -> bool {
        params.iter().any(|(_, ty, _, inout)| *inout || matches!(ty, Ty::Fn(..))) ||
            args.iter().any(|arg| matches!(arg.value, Expr::Inout { .. } | Expr::Lambda { .. }))
    }

    fn protect_result(&mut self, ty: &Ty, temp: &str, cleanups: String) -> String {
        if cleanups.is_empty() || !self.ownership_kinds_in(ty, &mut HashSet::new(), false).0 { return cleanups; }
        let hook = self.ownership_hook(ty, "drop");
        let size = Self::cleanup_size(ty, temp);
        format!("KeelCleanupNode *{temp}_slot = keel_cleanup_bind({hook}, NULL, &{temp}, {size});\n{cleanups}keel_cleanup_cancel({temp}_slot);\n")
    }

    fn stage_field(&mut self, pre: &mut String, transfers: &mut String, ty: &Ty, place: &str) {
        if !self.ownership_kinds_in(ty, &mut HashSet::new(), false).0 { return; }
        self.needs_stack_probe = true;
        let slot = format!("__field_slot_{}", self.next_tmp());
        let hook = self.ownership_hook(ty, "drop");
        let size = Self::cleanup_size(ty, place);
        pre.push_str(&format!("KeelCleanupNode *{slot} = keel_cleanup_bind({hook}, NULL, &({place}), {size});\n"));
        let cancel = format!("keel_cleanup_cancel({slot});\n");
        let drop = self.ownership_code(place, ty, "drop");
        self.cleanup_scopes.last_mut().unwrap().cleanups.push(format!("{cancel}{drop}"));
        transfers.push_str(&cancel);
    }

    fn begin_call(&mut self) {
        self.cleanup_scopes.push(CleanupScope { cleanups: Vec::new(), is_loop: false });
    }

    fn call_value(
        &mut self, pre: &mut String, value: String, ty: &Ty, borrowed: bool,
        spill: bool, pin_borrow: bool,
    ) -> String {
        let (managed, affine) = self.ownership_kinds(ty);
        let pin = managed && !affine && borrowed && pin_borrow;
        let drop = managed && !borrowed;
        if !spill && !pin && !drop { return value; }

        let ct = self.c_type(ty);
        let temp = format!("__arg_{}", self.next_tmp());
        pre.push_str(&format!("{} {} = {};\n", ct, temp, value));
        if pin { pre.push_str(&self.ownership_code(&temp, ty, "retain")); }
        if pin || drop {
            return self.bind_local(&temp, ty, pre).0;
        }
        temp
    }

    fn emit_call_args(
        &mut self, params: &[(String, Ty, bool, bool)], args: &[CallArg],
        pre: &mut String, c_args: &mut Vec<String>, line: usize, may_invalidate: bool, supports_persist: bool,
    ) -> Result<(), String> {
        let last_effect = args.iter().rposition(|arg| !Self::simple_arg(&arg.value));
        for (i, a) in args.iter().enumerate() {
            let expected = params.get(i).map(|(_, t, _, _)| t);
            let (pa, ac, at) = self.emit_expr(&a.value, expected)?;
            if let Some(exp) = expected { self.check_nominal_compat(exp, &at, line)?; }
            pre.push_str(&pa);
            let ty = expected.unwrap_or(&at);
            let coerced = self.coerce_ret(ac, &at, ty);
            let inout = matches!(a.value, Expr::Inout { .. }) || params.get(i).map(|p| p.3).unwrap_or(false);
            let snapshot = last_effect.map(|n| i < n).unwrap_or(false);
            let spill = snapshot || i + 1 < args.len() && !Self::simple_arg(&a.value);
            if inout {
                if spill {
                    let ct = self.c_type(ty);
                    let temp = format!("__arg_ptr_{}", self.next_tmp());
                    pre.push_str(&format!("{} *{} = {};\n", ct, temp, coerced));
                    c_args.push(temp);
                } else {
                    c_args.push(coerced);
                }
                if params.get(i).is_some_and(Self::inout_persists) {
                    let flag = self.persisted_place(&a.value);
                    if supports_persist { c_args.push(flag); }
                    else if flag != "false" { return Err("cannot pass persisted storage as inout to a foreign function".into()); }
                }
                continue;
            }
            let borrowed = self.expr_is_borrow(&a.value);
            c_args.push(self.call_value(pre, coerced, ty, borrowed, spill, snapshot || may_invalidate));
        }
        Ok(())
    }

    fn finish_call(&mut self, mut pre: String, call: String, ty: &Ty, void: bool) -> (String, String, Ty) {
        let cleanup = self.cleanup_scopes.pop().unwrap().cleanups;
        if cleanup.is_empty() && !void { return (pre, call, ty.clone()); }
        let value = if *ty == Ty::Unit {
            pre.push_str(&format!("(void)({});\n", call));
            "0".to_string()
        } else {
            let ct = self.c_type(ty);
            let name = format!("__call_{}", self.next_tmp());
            pre.push_str(&format!("{} {} = {};\n", ct, name, call));
            name
        };
        for drop in cleanup.iter().rev() { pre.push_str(drop); }
        (pre, value, ty.clone())
    }

    fn worker_callback(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Ident(n, _) => self.lookup_var(n).map(|v| self.worker_callbacks.contains(&v.c_name))
                .unwrap_or_else(|| self.fn_lookup.contains_key(&(self.cur_mod, n.clone()))),
            Expr::Field { obj, field, .. } => matches!(obj.as_ref(), Expr::Ident(n, _) if
                self.mod_alias_lookup.get(&(self.cur_mod, n.clone())).is_some_and(|idx|
                    self.fn_lookup.contains_key(&(*idx, field.clone())))),
            Expr::Lambda { params, body, .. } => {
                let bound = params.iter().map(|(name, _)| name.clone()).collect();
                let mut names = Vec::new();
                self.collect_free_idents_expr(body, &bound, &mut names, &mut HashSet::new());
                names.iter().filter_map(|n| self.lookup_var(n)).all(|v|
                    !v.is_mut && !v.is_ptr && (self.concurrency_safe(&v.ty, Concurrency::Syncable) ||
                    self.worker_callbacks.contains(&v.c_name)))
            }
            _ => false,
        }
    }

    fn record_readonly_args(&mut self, sig: &FnSig, args: &[CallArg], skip: usize) {
        for (arg, (name, ty, _, _)) in args.iter().zip(sig.params.iter().skip(skip)) {
            if !matches!(ty, Ty::Vec(_) | Ty::HeapMap(..) | Ty::HeapSet(_) | Ty::Own(_) | Ty::Struct(_) | Ty::Tuple(_) | Ty::Enum(_)) {
                continue;
            }
            if self.readonly_receiver(&arg.value) {
                self.readonly_params.insert((sig.c_name.clone(), name.clone()));
            }
        }
    }

    fn emit_direct_call(&mut self, sig: &FnSig, args: &[CallArg], line: usize) -> Result<(String, String, Ty), String> {
        self.check_unsafe_call(sig, line)?;
        self.record_readonly_args(sig, args, 0);
        if matches!(sig.c_name.as_str(), "m_std_http__serve" | "m_std_net__serve")
            && !args.get(3).is_some_and(|a| self.worker_callback(&a.value)) {
            return Err(format!("line {}: worker handler requires immutable Syncable captures", line));
        }
        let mut pre = String::new();
        let mut c_args = Vec::new();
        self.begin_call();
        let invalidate = Self::call_may_invalidate(&sig.params, args);
        self.emit_call_args(&sig.params, args, &mut pre, &mut c_args, line, invalidate, !sig.is_extern)?;
        if Self::has_heap_receiver(sig) { c_args.push("false".to_string()); }
        let call = format!("{}({})", sig.c_name, c_args.join(", "));
        Ok(self.finish_call(pre, call, &sig.ret, sig.is_extern && sig.ret == Ty::Unit))
    }

    fn emit_user_method(
        &mut self, sig: &FnSig, mut pre: String, receiver: String, receiver_ty: &Ty,
        args: &[CallArg], line: usize, heap: bool, persisted: &str,
    ) -> Result<(String, String, Ty), String> {
        self.check_unsafe_call(sig, line)?;
        self.record_readonly_args(sig, args, 1);
        self.begin_call();
        let mutable = Self::has_heap_receiver(sig);
        let effect = args.iter().any(|a| !Self::simple_arg(&a.value));
        let invalidate = Self::call_may_invalidate(&sig.params, args);
        let self_arg = if heap {
            let receiver = self.call_value(&mut pre, receiver, receiver_ty, true, effect, effect || invalidate);
            if mutable { receiver } else { format!("(*({}))", receiver) }
        } else if mutable {
            if effect {
                let ct = self.c_type(receiver_ty);
                let temp = format!("__self_{}", self.next_tmp());
                pre.push_str(&format!("{} *{} = &({});\n", ct, temp, receiver));
                temp
            } else { format!("&({})", receiver) }
        } else {
            self.call_value(&mut pre, receiver, receiver_ty, true, effect, effect || invalidate)
        };
        let mut c_args = vec![self_arg];
        self.emit_call_args(sig.params.get(1..).unwrap_or(&[]), args, &mut pre, &mut c_args, line, invalidate || mutable, !sig.is_extern)?;
        if mutable { c_args.push(persisted.to_string()); }
        let call = format!("{}({})", sig.c_name, c_args.join(", "));
        Ok(self.finish_call(pre, call, &sig.ret, false))
    }

    fn emit_method_call(
        &mut self,
        mut pre: String,
        oc: String,
        ot: Ty,
        method: &str,
        args: &[CallArg],
        _expected: Option<&Ty>,
        line: usize,
        heap_receiver: &str,
    ) -> Result<(String, String, Ty), String> {
        if Self::has_niche(&ot) && matches!(method, "handle" | "free" | "retain" | "release" | "is_null") {
            return Err(format!("manual .{}() is not available on managed values", method));
        }
        // User impl methods (struct, enum, or nominal newtype)
        if let Ty::Struct(ref cn) | Ty::Enum(ref cn) | Ty::Newtype(ref cn) | Ty::Opaque(ref cn) = ot {
            if let Some(sig) = self.methods.get(&(cn.clone(), method.to_string())).cloned() {
                return self.emit_user_method(&sig, pre, oc, &ot, args, line, false, heap_receiver);
            }
        }

        // Built-in methods by receiver type
        if let Ty::Protected(k, inner) = &ot {
            let guard = match (*k, method) {
                (Protection::Mutex, "lock") => Some(Protection::MutexGuard),
                (Protection::RwLock, "read") => Some(Protection::RwReadGuard),
                (Protection::RwLock, "write") => Some(Protection::RwWriteGuard),
                _ => None,
            };
            if let Some(kind) = guard {
                if !args.is_empty() { return Err(format!("{} expects zero arguments", method)); }
                return Ok((pre, format!("keel_protect_lock({}, {})", oc, kind != Protection::RwReadGuard), Ty::Protected(kind, inner.clone())));
            }
            if *k == Protection::Frozen && method == "clone" {
                let ct = self.c_type(&ot);
                let tmp = format!("__frozen_copy_{}", self.next_tmp());
                pre.push_str(&format!("{} {} = {};\nkeel_shared_retain({});\n", ct, tmp, oc, tmp));
                return Ok((pre, tmp, ot));
            }
        }
        match ot {
            Ty::Newtype(ref cn) => match method {
                "raw" => Ok((pre, oc, self.newtype_base(cn))),
                "to_string" => Ok((pre, self.val_to_str_expr(&oc, &ot), Ty::Str)),
                _ => Err(format!("unknown method '{}' on newtype {}", method, cn)),
            },

            Ty::Str => match method {
                "len" => Ok((pre, format!("({}).len", oc), Ty::Int)),
                "is_empty" => Ok((pre, format!("(({}).len == 0)", oc), Ty::Bool)),
                "as_bytes" => Ok((pre, oc, Ty::Bytes)),
                "copy" => Ok((pre, format!("keel_str_copy({})", oc), Ty::Str)),
                "cmp" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&Ty::Str))?;
                    self.check_nominal_compat(&Ty::Str, &t1, line)?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_cmp({}, {})", oc, c1), Ty::Int))
                }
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

            Ty::Bytes => match method {
                "len" => Ok((pre, format!("({}).len", oc), Ty::Int)),
                "is_empty" => Ok((pre, format!("(({}).len == 0)", oc), Ty::Bool)),
                "as_str" => Ok((pre, oc, Ty::Str)),
                "copy" => Ok((pre, format!("keel_str_copy({})", oc), Ty::Bytes)),
                "slice" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    Ok((pre, format!("keel_str_slice({}, {}, {})", oc, c1, c2), Ty::Bytes))
                }
                "byte_at" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_byte_at({}, {})", oc, c1), Ty::Byte))
                }
                "starts_with" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&Ty::Bytes))?;
                    self.check_nominal_compat(&Ty::Bytes, &t1, line)?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_starts_with({}, {})", oc, c1), Ty::Bool))
                }
                "ends_with" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&Ty::Bytes))?;
                    self.check_nominal_compat(&Ty::Bytes, &t1, line)?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_ends_with({}, {})", oc, c1), Ty::Bool))
                }
                "cmp" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&Ty::Bytes))?;
                    self.check_nominal_compat(&Ty::Bytes, &t1, line)?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_str_cmp({}, {})", oc, c1), Ty::Int))
                }
                "u16_be" | "u16_le" | "u32_be" | "u32_le" | "u64_be" | "u64_le" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    Ok((pre, format!("keel_bytes_{}({}, {})", method, oc, c1), Ty::Int))
                }
                _ => Err(format!("unknown Bytes method '{}'", method)),
            },

            Ty::Buf => match method {
                "push" | "push_str" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, None)?;
                    pre.push_str(&p1);
                    let s = self.val_to_str_expr(&c1, &t1);
                    pre.push_str(&format!("keel_buf_push_str({}, {});\n", oc, s));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "push_bytes" => {
                    let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&Ty::Bytes))?;
                    self.check_nominal_compat(&Ty::Bytes, &t1, line)?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_buf_push_str({}, {});\n", oc, c1));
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
                "put_u16_be" | "put_u16_le" | "put_u32_be" | "put_u32_le" | "put_u64_be" | "put_u64_le" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    pre.push_str(&format!("keel_buf_{}({}, {});\n", method, oc, c1));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "len" => Ok((pre, format!("(({})->len)", oc), Ty::Int)),
                "clear" => {
                    pre.push_str(&format!("({})->len = 0;\n", oc));
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "finish" => Ok((pre, format!("keel_buf_finish({})", oc), Ty::Str)),
                "finish_bytes" => Ok((pre, format!("keel_buf_finish({})", oc), Ty::Bytes)),
                _ => Err(format!("unknown Buf method '{}'", method)),
            },

            Ty::List(elem_ty) => match method {
                "len" => Ok((pre, format!("keel_list_len({})", oc), Ty::Int)),
                "is_empty" => Ok((pre, format!("(keel_list_len({}) == 0)", oc), Ty::Bool)),
                "push" => {
                    let (p1, c1, t1) = self.emit_owned_expr(&args[0].value, Some(&elem_ty))?;
                    self.check_nominal_compat(&elem_ty, &t1, line)?;
                    pre.push_str(&p1);
                    let ect = self.c_type(&elem_ty);
                    let ev = format!("__pe_{}", self.next_tmp());
                    let coerced = self.coerce_ret(c1, &t1, &elem_ty);
                    if self.has_ownership(&elem_ty) {
                        let retain = self.ownership_hook(&elem_ty, "retain");
                        let drop = self.ownership_hook(&elem_ty, "drop");
                        pre.push_str(&format!("{} {} = {};\nkeel_list_push_tracked(&{}, &{}, (int32_t)sizeof({}), {}, {});\n", ect, ev, coerced, oc, ev, ect, retain, drop));
                    } else {
                        pre.push_str(&format!("{} {} = {};\nkeel_list_push_sized(&{}, &{}, (int32_t)sizeof({}));\n", ect, ev, coerced, oc, ev, ect));
                    }
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                "get" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    pre.push_str(&p1);
                    let ect = self.c_type(&elem_ty);
                    Ok((
                        pre,
                        format!("(*({} *)keel_list_get_ptr_sized({}, {}, (int32_t)sizeof({})))", ect, oc, c1, ect),
                        *elem_ty,
                    ))
                }
                "set" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                    let (p2, c2, t2) = self.emit_owned_expr(&args[1].value, Some(&elem_ty))?;
                    self.check_nominal_compat(&elem_ty, &t2, line)?;
                    pre.push_str(&p1);
                    pre.push_str(&p2);
                    let ect = self.c_type(&elem_ty);
                    let ev = format!("__se_{}", self.next_tmp());
                    let coerced = self.coerce_ret(c2, &t2, &elem_ty);
                    pre.push_str(&format!(
                        "{} {} = {};\nkeel_list_set_sized(&{}, {}, &{}, (int32_t)sizeof({}));\n",
                        ect, ev, coerced, oc, c1, ev, ect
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
                "sort_by" => {
                    let cmp_ty = Ty::Fn(vec![(*elem_ty).clone(), (*elem_ty).clone()], Box::new(Ty::Int));
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&cmp_ty))?;
                    pre.push_str(&p1);
                    let ect = self.c_type(&elem_ty);
                    let m = self.mangle_ty(&elem_ty);
                    let helper = format!("__keel_sort_by_{}", m);
                    if self.needed_helpers.insert(helper.clone()) {
                        let proto = format!("static void {}(KeelList *xs, KeelClosure cmp);\n", helper);
                        self.lifted_decls.push_str(&proto);
                        let def = format!(
                            "static void {}(KeelList *xs, KeelClosure cmp) {{\n\
    if (!xs || !xs->hdr || xs->hdr->len <= 1) return;\n\
    keel_list_make_unique(xs);\n\
    {t} *a = ({t} *)xs->hdr->data;\n\
    int64_t n = xs->hdr->len;\n\
    int64_t (*cfn)(void *, {t}, {t}) = (int64_t (*)(void *, {t}, {t}))cmp.fn;\n\
    void *cenv = cmp.env;\n\
    int64_t slo[64], shi[64];\n\
    int sp = 0;\n\
    slo[sp] = 0; shi[sp] = n - 1; sp++;\n\
    while (sp > 0) {{\n\
        sp--;\n\
        int64_t lo = slo[sp], hi = shi[sp];\n\
        while (hi - lo > 16) {{\n\
            int64_t mid = lo + ((hi - lo) >> 1);\n\
            if (cfn(cenv, a[mid], a[lo]) < 0) {{ {t} _t = a[lo]; a[lo] = a[mid]; a[mid] = _t; }}\n\
            if (cfn(cenv, a[hi], a[lo]) < 0) {{ {t} _t = a[lo]; a[lo] = a[hi]; a[hi] = _t; }}\n\
            if (cfn(cenv, a[hi], a[mid]) < 0) {{ {t} _t = a[mid]; a[mid] = a[hi]; a[hi] = _t; }}\n\
            {t} pivot = a[mid];\n\
            int64_t i = lo, j = hi;\n\
            for (;;) {{\n\
                while (cfn(cenv, a[i], pivot) < 0) i++;\n\
                while (cfn(cenv, a[j], pivot) > 0) j--;\n\
                if (i >= j) break;\n\
                {t} _t = a[i]; a[i] = a[j]; a[j] = _t;\n\
                i++; j--;\n\
            }}\n\
            if (j - lo < hi - j) {{\n\
                if (j + 1 < hi) {{ slo[sp] = j + 1; shi[sp] = hi; sp++; }}\n\
                hi = j;\n\
            }} else {{\n\
                if (lo < j) {{ slo[sp] = lo; shi[sp] = j; sp++; }}\n\
                lo = j + 1;\n\
            }}\n\
        }}\n\
        for (int64_t i = lo + 1; i <= hi; i++) {{\n\
            {t} key = a[i];\n\
            int64_t j = i - 1;\n\
            while (j >= lo && cfn(cenv, a[j], key) > 0) {{\n\
                a[j + 1] = a[j];\n\
                j--;\n\
            }}\n\
            a[j + 1] = key;\n\
        }}\n\
    }}\n\
}}\n\n",
                            helper,
                            t = ect
                        );
                        self.lifted_defs.push_str(&def);
                    }
                    if self.expr_is_borrow(&args[0].value) {
                        pre.push_str(&format!("{}(&({}), {});\n", helper, oc, c1));
                    } else {
                        let temp = format!("__cmp_{}", self.next_tmp());
                        pre.push_str(&format!("KeelClosure {} = {};\n{}(&({}), {});\nkeel_closure_release({});\n", temp, c1, helper, oc, temp, temp));
                    }
                    Ok((pre, "0".to_string(), Ty::Unit))
                }
                _ => Err(format!("unknown List method '{}'", method)),
            },

            Ty::Map(val_ty, int) => {
                let prefix = Self::map_prefix(int);
                let key_ty = Self::map_key_type(int);
                match method {
                    "len" => Ok((pre, format!("{}len({})", prefix, oc), Ty::Int)),
                    "is_empty" => Ok((pre, format!("({}len({}) == 0)", prefix, oc), Ty::Bool)),
                    "has" => {
                        let (p1, c1) = self.emit_map_key(args, &key_ty)?;
                        pre.push_str(&p1);
                        Ok((pre, format!("{}has({}, {})", prefix, oc, c1), Ty::Bool))
                    }
                    "set" => {
                        let (p1, c1) = self.emit_map_key(args, &key_ty)?;
                        let (p2, c2, t2) = self.emit_owned_expr(&args[1].value, Some(&val_ty))?;
                        pre.push_str(&p1);
                        pre.push_str(&p2);
                        let coerced = self.coerce_ret(c2, &t2, &val_ty);
                        let packed = self.pack_map_val(&mut pre, &coerced, &val_ty);
                        let f = if self.has_ownership(&val_ty) { "set_owned" } else { "set" };
                        pre.push_str(&format!("{}{}(&{}, {}, {});\n", prefix, f, oc, c1, packed));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "get" => {
                        let (p1, c1) = self.emit_map_key(args, &key_ty)?;
                        pre.push_str(&p1);
                        let opt_ty = Ty::Option(val_ty.clone());
                        let oct = self.c_type(&opt_ty);
                        let rawv = format!("__mr_{}", self.next_tmp());
                        let fv = format!("__mf_{}", self.next_tmp());
                        let outv = format!("__mo_{}", self.next_tmp());
                        let unpacked = self.unpack_map_val(&rawv, &val_ty);
                        let some = self.option_some(&unpacked, &val_ty);
                        let none = self.option_none(&opt_ty);
                        pre.push_str(&format!(
                            "int64_t {} = 0;\nbool {} = {}get({}, {}, &{});\n{} {} = {} ? {} : {};\n",
                            rawv, fv, prefix, oc, c1, rawv, oct, outv, fv, some, none
                        ));
                        Ok((pre, outv, opt_ty))
                    }
                    "remove" => {
                        let (p1, c1) = self.emit_map_key(args, &key_ty)?;
                        pre.push_str(&p1);
                        Ok((pre, format!("{}remove(&{}, {})", prefix, oc, c1), Ty::Bool))
                    }
                    "keys" => Ok((pre, format!("{}keys({})", prefix, oc), Ty::List(Box::new(key_ty)))),
                    _ => Err(format!("unknown Map method '{}'", method)),
                }
            },
            Ty::Set(int) => {
                let prefix = Self::map_prefix(int);
                let key_ty = Self::map_key_type(int);
                match method {
                    "len" => Ok((pre, format!("{}len({})", prefix, oc), Ty::Int)),
                    "is_empty" => Ok((pre, format!("({}len({}) == 0)", prefix, oc), Ty::Bool)),
                    "values" | "to_list" => Ok((pre, format!("{}keys({})", prefix, oc), Ty::List(Box::new(key_ty)))),
                    "has" | "remove" | "add" | "insert" => {
                        let (p1, c1) = self.emit_map_key(args, &key_ty)?;
                        pre.push_str(&p1);
                        match method {
                            "has" => Ok((pre, format!("{}has({}, {})", prefix, oc, c1), Ty::Bool)),
                            "remove" => Ok((pre, format!("{}remove(&{}, {})", prefix, oc, c1), Ty::Bool)),
                            _ => {
                                pre.push_str(&format!("{}set(&{}, {}, 1);\n", prefix, oc, c1));
                                Ok((pre, "0".into(), Ty::Unit))
                            }
                        }
                    }
                    _ => Err(format!("unknown Set method '{}'", method)),
                }
            },

            Ty::Option(inner) => match method {
                "is_some" => Ok((pre, Self::option_test(&oc, &inner), Ty::Bool)),
                "is_none" => Ok((pre, format!("(!{})", Self::option_test(&oc, &inner)), Ty::Bool)),
                "unwrap" => {
                    let ov = format!("__ou_{}", self.next_tmp());
                    let oct = self.c_type(&Ty::Option(inner.clone()));
                    pre.push_str(&format!(
                        "{} {} = {};\nif (!{}) keel_trap(\"unwrap on None\");\n",
                        oct, ov, oc, Self::option_test(&ov, &inner)
                    ));
                    Ok((pre, Self::option_value(&ov, &inner), *inner))
                }
                "unwrap_or" => {
                    let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&inner))?;
                    pre.push_str(&p1);
                    let ov = format!("__ouo_{}", self.next_tmp());
                    let oct = self.c_type(&Ty::Option(inner.clone()));
                    pre.push_str(&format!("{} {} = {};\n", oct, ov, oc));
                    Ok((pre, format!("({} ? {} : ({}))", Self::option_test(&ov, &inner), Self::option_value(&ov, &inner), c1), *inner))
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

            Ty::Boxed(inner) => match method {
                "unbox" => Ok((pre, format!("(*({}))", oc), *inner)),
                _ => Err(format!("unknown Box method '{}'", method)),
            },

            Ty::Weak(inner) => match method {
                "upgrade" => {
                    let ct = self.c_type(&inner);
                    Ok((pre, format!("(({} *)keel_weak_upgrade({}))", ct, oc), Ty::Option(Box::new(Ty::Shared(inner)))))
                }
                "clone" => {
                    let ct = self.c_type(&inner);
                    let tmp = format!("__weak_{}", self.next_tmp());
                    pre.push_str(&format!("{} *{} = {};\nkeel_weak_retain({});\n", ct, tmp, oc, tmp));
                    Ok((pre, tmp, Ty::Weak(inner)))
                }
                _ => Err(format!("unknown Weak method '{}'", method)),
            },

            Ty::Shared(ref inner) | Ty::Own(ref inner) => match method {
                "get" => {
                    let value = format!("(*({}))", oc);
                    let value = if matches!(ot, Ty::Shared(_)) && matches!(inner.as_ref(), Ty::Str | Ty::Bytes) {
                        format!("keel_str_copy({})", value)
                    } else { value };
                    Ok((pre, value, (**inner).clone()))
                },
                "clone" if matches!(ot, Ty::Shared(_)) => {
                    let ct = self.c_type(inner);
                    let tmp = format!("__shared_{}", self.next_tmp());
                    pre.push_str(&format!("{} *{} = {};\nkeel_shared_retain({});\n", ct, tmp, oc, tmp));
                    Ok((pre, tmp, ot))
                }
                "downgrade" if matches!(ot, Ty::Shared(_)) => {
                    let ct = self.c_type(inner);
                    Ok((pre, format!("(({} *)keel_weak_downgrade({}))", ct, oc), Ty::Weak(inner.clone())))
                }
                _ => {
                    if let Ty::Struct(ref cn) | Ty::Enum(ref cn) | Ty::Newtype(ref cn) | Ty::Opaque(ref cn) = inner.as_ref() {
                        if let Some(sig) = self.methods.get(&(cn.clone(), method.to_string())).cloned() {
                            return self.emit_user_method(&sig, pre, oc, &ot, args, line, true, "true");
                        }
                    }
                    Err(format!("unknown heap object method '{}'", method))
                }
            },

            Ty::Vec(inner) => {
                let is_str = *inner == Ty::Str || *inner == Ty::Bytes;
                if matches!(method, "set" | "push") { self.check_heap_element(&inner)?; }
                match method {
                    "is_empty" => {
                        let f = if is_str { "keel_strvec_len" } else { "keel_intvec_len" };
                        Ok((pre, format!("({}({}) == 0)", f, oc), Ty::Bool))
                    }
                    "len" => {
                        let f = if is_str { "keel_strvec_len" } else { "keel_intvec_len" };
                        Ok((pre, format!("{}({})", f, oc), Ty::Int))
                    }
                    "get" => {
                        let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        pre.push_str(&p1);
                        if is_str {
                            Ok((pre, format!("keel_strvec_get({}, {})", oc, c1), *inner))
                        } else {
                            let raw = format!("keel_intvec_get({}, {})", oc, c1);
                            let unpacked = self.heap_element_unpack(&raw, &inner);
                            Ok((pre, unpacked, *inner))
                        }
                    }
                    "get_copy" => {
                        let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        pre.push_str(&p1);
                        if is_str {
                            Ok((pre, format!("keel_strvec_get_copy({}, {})", oc, c1), *inner))
                        } else {
                            let raw = format!("keel_intvec_get({}, {})", oc, c1);
                            let unpacked = self.heap_element_unpack(&raw, &inner);
                            Ok((pre, unpacked, *inner))
                        }
                    }
                    "set" => {
                        let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        let (p2, c2, t2) = self.emit_owned_expr(&args[1].value, Some(&inner))?;
                        pre.push_str(&p1);
                        pre.push_str(&p2);
                        if is_str {
                            pre.push_str(&format!("keel_strvec_set({}, {}, {});\n", oc, c1, c2));
                        } else {
                            let c2 = self.coerce_ret(c2, &t2, &inner);
                            let packed = self.heap_element_pack(&mut pre, &c2, &inner);
                            pre.push_str(&format!("keel_intvec_set({}, {}, {});\n", oc, c1, packed));
                        }
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "push" => {
                        let (p1, c1, t1) = self.emit_owned_expr(&args[0].value, Some(&inner))?;
                        pre.push_str(&p1);
                        if is_str {
                            pre.push_str(&format!("keel_strvec_push({}, {});\n", oc, c1));
                        } else {
                            let c1 = self.coerce_ret(c1, &t1, &inner);
                            let packed = self.heap_element_pack(&mut pre, &c1, &inner);
                            pre.push_str(&format!("keel_intvec_push({}, {});\n", oc, packed));
                        }
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "remove_swap" => {
                        let (p1, c1, _) = self.emit_expr(&args[0].value, Some(&Ty::Int))?;
                        pre.push_str(&p1);
                        let f = if is_str { "keel_strvec_remove_swap" } else { "keel_intvec_remove_swap" };
                        pre.push_str(&format!("{}({}, {});\n", f, oc, c1));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "remove_val" => {
                        if self.heap_element_boxed(&inner) || is_str {
                            return Err("remove_val requires a scalar or handle element".into());
                        }
                        let (p1, c1, t1) = self.emit_expr(&args[0].value, Some(&inner))?;
                        pre.push_str(&p1);
                        let packed = self.pack_shared_i64(&c1, &t1);
                        Ok((pre, format!("keel_intvec_remove_val({}, {})", oc, packed), Ty::Bool))
                    }
                    "clear" => {
                        let f = if is_str { "keel_strvec_clear" } else { "keel_intvec_clear" };
                        pre.push_str(&format!("{}({});\n", f, oc));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    _ => Err(format!("unknown Vec method '{}'", method)),
                }
            }

            Ty::HeapMap(inner, int) => {
                let kind = if int { "hintmap" } else { "strmap" };
                let key_ty = if int { Ty::Int } else { Ty::Str };
                let string = matches!(inner.as_ref(), Ty::Str | Ty::Bytes);
                let suffix = if string { "_str" } else { "" };
                if matches!(method, "set" | "push") { self.check_heap_element(&inner)?; }
                match method {
                    "is_empty" => Ok((pre, format!("(keel_{}_len({}) == 0)", kind, oc), Ty::Bool)),
                    "len" => Ok((pre, format!("keel_{}_len({})", kind, oc), Ty::Int)),
                    "has" | "del" => {
                        let (p, key, _) = self.emit_expr(&args[0].value, Some(&key_ty))?;
                        pre.push_str(&p);
                        if method == "del" {
                            pre.push_str(&format!("keel_{}_del{}({}, {});\n", kind, suffix, oc, key));
                            Ok((pre, "0".to_string(), Ty::Unit))
                        } else {
                            Ok((pre, format!("keel_{}_has({}, {})", kind, oc, key), Ty::Bool))
                        }
                    }
                    "get" | "get_or" => {
                        let (p, key, _) = self.emit_expr(&args[0].value, Some(&key_ty))?;
                        pre.push_str(&p);
                        if method == "get" && Self::has_niche(&inner) {
                            let raw = format!("keel_{}_get({}, {}, 0LL)", kind, oc, key);
                            let value = self.heap_element_unpack(&raw, &inner);
                            return Ok((pre, value, Ty::Option(inner)));
                        }
                        let key_ct = self.c_type(&key_ty);
                        let tmp_key = format!("__heap_key_{}", self.next_tmp());
                        pre.push_str(&format!("{} {} = {};\n", key_ct, tmp_key, key));
                        let key = tmp_key;
                        let tmp = format!("__heap_get_{}", self.next_tmp());
                        let ct = self.c_type(&inner);
                        let (p_default, default) = if method == "get_or" {
                            let (p, value, dt) = self.emit_expr(&args[1].value, Some(&inner))?;
                            (p, self.coerce_ret(value, &dt, &inner))
                        } else { (String::new(), format!("({}){{0}}", ct)) };
                        let found = if string {
                            format!("keel_{}_get_str({}, {}, (KeelStr){{0}})", kind, oc, key)
                        } else {
                            self.heap_element_unpack(&format!("keel_{}_get({}, {}, 0LL)", kind, oc, key), &inner)
                        };
                        pre.push_str(&format!("{} {};\nif (keel_{}_has({}, {})) {{\n{} = {};\n}} else {{\n{}{} = {};\n}}\n", ct, tmp, kind, oc, key, tmp, found, p_default, tmp, default));
                        Ok((pre, tmp, *inner))
                    }
                    "set" => {
                        let (p, key, _) = self.emit_expr(&args[0].value, Some(&key_ty))?;
                        let (pv, val, t) = self.emit_owned_expr(&args[1].value, Some(&inner))?;
                        pre.push_str(&p);
                        pre.push_str(&pv);
                        let val = self.coerce_ret(val, &t, &inner);
                        let storage = if string { val } else { self.heap_element_pack(&mut pre, &val, &inner) };
                        pre.push_str(&format!("keel_{}_set{}({}, {}, {});\n", kind, suffix, oc, key, storage));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "keys" => Ok((pre, format!("keel_{}_keys({})", kind, oc), Ty::List(Box::new(key_ty)))),
                    "clear" => {
                        pre.push_str(&format!("keel_{}_clear{}({});\n", kind, suffix, oc));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    _ => Err(format!("unknown HeapMap method '{}'", method)),
                }
            }

            Ty::HeapSet(key_ty) => {
                let kind = Self::heap_set_key_kind(&key_ty)?;
                let managed = Self::heap_set_managed_key(&key_ty);
                match method {
                    "len" => Ok((pre, format!("keel_{}_len({})", kind, oc), Ty::Int)),
                    "is_empty" => Ok((pre, format!("(keel_{}_len({}) == 0)", kind, oc), Ty::Bool)),
                    "keys" | "values" | "to_list" => {
                        if managed { return Err("managed HeapSet elements cannot be enumerated".to_string()); }
                        Ok((pre, format!("keel_{}_keys({})", kind, oc), Ty::List(key_ty)))
                    }
                    "clear" => {
                        pre.push_str(&format!("keel_{}_clear({});\n", kind, oc));
                        Ok((pre, "0".to_string(), Ty::Unit))
                    }
                    "has" | "contains" | "insert" | "add" | "remove" | "del" => {
                        if args.len() != 1 { return Err(format!("HeapSet.{} expects one argument", method)); }
                        let arg = &args[0].value;
                        let insert = matches!(method, "insert" | "add");
                        let (p, key, ty) = if managed && insert {
                            self.emit_owned_expr(arg, Some(&key_ty))?
                        } else {
                            self.emit_expr(arg, Some(&key_ty))?
                        };
                        self.check_nominal_compat(&key_ty, &ty, line)?;
                        pre.push_str(&p);
                        let key = self.coerce_ret(key, &ty, &key_ty);
                        let mut after = String::new();
                        let key = if managed {
                            let ct = self.c_type(&key_ty);
                            let value = format!("__set_key_{}", self.next_tmp());
                            pre.push_str(&format!("{} {} = {};\n", ct, value, key));
                            if !insert && !self.expr_is_borrow(arg) { after = self.ownership_code(&value, &key_ty, "drop"); }
                            self.pack_shared_i64(&value, &key_ty)
                        } else { key };
                        match method {
                            "insert" | "add" => {
                                let stored = if managed { key.as_str() } else { "1LL" };
                                pre.push_str(&format!("keel_{}_set({}, {}, {});\n", kind, oc, key, stored));
                                Ok((pre, "0".to_string(), Ty::Unit))
                            }
                            "remove" | "del" => {
                                pre.push_str(&format!("keel_{}_del({}, {});\n{}", kind, oc, key, after));
                                Ok((pre, "0".to_string(), Ty::Unit))
                            }
                            _ => {
                                let test = format!("keel_{}_has({}, {})", kind, oc, key);
                                if after.is_empty() { return Ok((pre, test, Ty::Bool)); }
                                let found = format!("__set_has_{}", self.next_tmp());
                                pre.push_str(&format!("bool {} = {};\n{}", found, test, after));
                                Ok((pre, found, Ty::Bool))
                            }
                        }
                    }
                    _ => Err(format!("unknown HeapSet method '{}'", method)),
                }
            }

            Ty::Int if matches!(method, "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "wrapping_neg") => {
                let arity = usize::from(method != "wrapping_neg");
                if args.len() != arity {
                    return Err(format!("line {}: Int.{} expects {} argument(s)", line, method, arity));
                }
                let mut operands = oc;
                if let Some(arg) = args.first() {
                    let (pa, ac, at) = self.emit_expr(&arg.value, Some(&Ty::Int))?;
                    if at != Ty::Int {
                        return Err(format!("line {}: Int.{} expects an Int argument", line, method));
                    }
                    pre.push_str(&pa);
                    operands.push_str(", ");
                    operands.push_str(&ac);
                }
                Ok((pre, format!("keel_{}_i64({})", method, operands), Ty::Int))
            }

            Ty::Struct(ref cn) if method == "to_slab" && self.structs.get(cn).is_some_and(|s| s.is_packed) => {
                if args.len() != 2 { return Err("to_slab expects 2 arguments (slab, offset)".into()); }
                let (p0, c0, _) = self.emit_expr(&args[0].value, None)?;
                let (p1, c1, _) = self.emit_expr(&args[1].value, Some(&Ty::Int))?;
                pre.push_str(&p0);
                pre.push_str(&p1);
                pre.push_str(&format!("__keel_to_slab_{}({}, ({}).handle, {});\n", cn, oc, c0, c1));
                Ok((pre, "0".to_string(), Ty::Unit))
            }

            Ty::U128 => match method {
                "lo" => Ok((pre, format!("keel_u128_lo({})", oc), Ty::Int)),
                "hi" => Ok((pre, format!("keel_u128_hi({})", oc), Ty::Int)),
                "is_zero" => Ok((pre, format!("(({}) == (KeelU128)0)", oc), Ty::Bool)),
                "add_overflows" => {
                    let (p0, c0, _) = self.emit_expr(&args[0].value, Some(&Ty::U128))?;
                    pre.push_str(&p0);
                    Ok((pre, format!("keel_u128_add_overflows({}, {})", oc, c0), Ty::Bool))
                }
                "sub_underflows" => {
                    let (p0, c0, _) = self.emit_expr(&args[0].value, Some(&Ty::U128))?;
                    pre.push_str(&p0);
                    Ok((pre, format!("keel_u128_sub_underflows({}, {})", oc, c0), Ty::Bool))
                }
                "to_string" => Ok((pre, format!("keel_str_from_u128({})", oc), Ty::Str)),
                _ => Err(format!("unknown U128 method '{}'", method)),
            },

            Ty::Int | Ty::U16 | Ty::U32 | Ty::U64 | Ty::Float | Ty::Bool | Ty::Byte => match method {
                "to_string" => Ok((pre, self.val_to_str_expr(&oc, &ot), Ty::Str)),
                _ => Err(format!("unknown primitive method '{}'", method)),
            },

            _ => Err(format!("{}:{}: unknown method '{}' on type {:?}", self.prog.modules[self.cur_mod].logical_name, line, method, ot)),
        }
    }

    fn emit_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        expected: Option<&Ty>,
    ) -> Result<(String, String, Ty), String> {
        let (ps, sc, st, borrowed) = self.emit_pattern_scrutinee(scrutinee)?;
        let sct = self.c_type(&st);
        let sv = format!("__ms_{}", self.next_tmp());
        let mut pre = format!("{}{} {} = {};\n", ps, sct, sv, sc);

        let (sv, drop) = self.bind_scrutinee(sv, &st, borrowed, &mut pre);
        let mut arm_codes = Vec::new();
        let mut res_ty = expected.cloned().unwrap_or(Ty::Unit);
        let mut has_value = false;

        let entry = self.moved.clone();
        let mut joined = HashSet::new();
        for arm in arms {
            self.moved = entry.clone();
            self.scopes.push(HashMap::new());
            let (cond, bind_code, cleanups) = self.emit_owned_pattern(&sv, &st, &arm.pat, &drop)?;
            self.bind_pattern_string_loans(scrutinee);
            self.cleanup_scopes.push(CleanupScope { cleanups, is_loop: false });
            let (pa, ac, at) = self.emit_owned_expr(&arm.body, expected)?;
            let cleanups = self.cleanup_scopes.pop().unwrap().cleanups.into_iter().rev().collect::<String>();
            self.scopes.pop();
            if !matches!(&arm.body, Expr::Block(b) | Expr::Unsafe(b) if Self::block_exits(b)) {
                joined.extend(self.moved.iter().cloned());
            }
            if at != Ty::Unit && at != Ty::Unknown {
                if !has_value && expected.is_none() {
                    res_ty = at.clone();
                }
                has_value = true;
            }
            arm_codes.push((cond, bind_code, pa, ac, at, cleanups));
        }

        self.moved = joined;
        if has_value || expected.map(|e| *e != Ty::Unit).unwrap_or(false) {
            let rct = self.c_type(&res_ty);
            let mv = format!("__mr_{}", self.next_tmp());
            pre.push_str(&format!("{} {};\nmemset(&{}, 0, sizeof({}));\n", rct, mv, mv, mv));
            for (idx, (cond, bind, pa, ac, at, cleanups)) in arm_codes.into_iter().enumerate() {
                let kw = if idx == 0 { "if" } else { "else if" };
                if contains_opaque(&res_ty) || contains_opaque(&at) {
                    self.check_nominal_compat(&res_ty, &at, 0)?;
                }
                let val_c = self.coerce_ret(ac, &at, &res_ty);
                pre.push_str(&format!(
                    "{} ({}) {{\n{}{}{} = {};\n{}}}\n",
                    kw, cond, bind, pa, mv, val_c, cleanups
                ));
            }
            Ok((pre, mv, res_ty))
        } else {
            for (idx, (cond, bind, pa, ac, _, cleanups)) in arm_codes.into_iter().enumerate() {
                let kw = if idx == 0 { "if" } else { "else if" };
                pre.push_str(&format!(
                    "{} ({}) {{\n{}{}(void)({});\n{}}}\n",
                    kw, cond, bind, pa, ac, cleanups
                ));
            }
            Ok((pre, "0".to_string(), Ty::Unit))
        }
    }

    fn bind_scrutinee(&mut self, name: String, ty: &Ty, borrowed: bool, pre: &mut String) -> (String, String) {
        if borrowed { return (name, String::new()); }
        self.begin_call();
        let (binding, _) = self.bind_local(&name, ty, pre);
        (binding, self.cleanup_scopes.pop().unwrap().cleanups.concat())
    }

    fn emit_pattern_scrutinee(&mut self, expr: &Expr) -> Result<(String, String, Ty, bool), String> {
        let (pre, value, ty) = self.emit_expr(expr, None)?;
        let borrowed = self.borrow_affine_projection(expr, &ty) ||
            (self.ownership_kinds(&ty).1 && matches!(expr, Expr::Ident(name, _) if matches!(self.lookup_var(name), Some(l) if l.drop_skip_var != "managed")));
        if borrowed { return Ok((pre, value, ty, true)); }
        let (pre, value, ty) = self.take_expression(expr, pre, value, ty)?;
        Ok((pre, value, ty, false))
    }

    fn bind_pattern_string_loans(&mut self, scrutinee: &Expr) {
        let sources = self.string_loan_sources(scrutinee);
        if sources.is_empty() { return; }
        let names: Vec<_> = self.scopes.last().unwrap().values()
            .filter(|v| self.type_carries_string(&v.ty, &mut HashSet::new()))
            .map(|v| v.c_name.clone()).collect();
        for name in names { self.string_loans.insert(name, sources.clone()); }
    }

    fn emit_owned_pattern(&mut self, sv: &str, st: &Ty, pat: &Pattern, drop: &str) -> Result<(String, String, Vec<String>), String> {
        let (cond, mut binds) = self.emit_pattern_match(sv, st, pat)?;
        let mut cleanups = if drop.is_empty() { Vec::new() } else { vec![drop.to_string()] };
        if !drop.is_empty() && self.ownership_kinds(st).1 {
            let fields: Vec<(String, String, Ty)> = match (pat, st) {
                (Pattern::Ident(name), _) => vec![(name.clone(), sv.into(), st.clone())],
                (Pattern::Some(name), Ty::Option(t)) => vec![(name.clone(), Self::option_value(sv, t), *t.clone())],
                (Pattern::Ok(name), Ty::Result(t)) => vec![(name.clone(), format!("{sv}.ok"), *t.clone())],
                (Pattern::Enum { variant, bindings, .. }, Ty::Enum(cn)) =>
                    self.enums[cn].variants.iter().find(|v| v.name == *variant).unwrap().fields.iter()
                        .enumerate().map(|(i, (field, ty, _))| (
                            bindings.get(i).cloned().unwrap_or_else(|| "_".into()),
                            format!("{sv}.data.v_{variant}.{field}"), ty.clone())).collect(),
                _ => Vec::new(),
            };
            if !fields.is_empty() {
                let slot = &self.cleanup_slots[sv];
                binds.push_str(&format!("{slot}->moved = true;\n"));
            }
            for (name, place, ty) in fields {
                if !self.has_ownership(&ty) { continue; }
                let local = self.scopes.last().unwrap().get(&name).cloned();
                let cname = if let Some(v) = &local { v.c_name.clone() } else {
                    let tmp = format!("__ignored_{}", self.next_tmp());
                    binds.push_str(&format!("{} {tmp} = {place};\n", self.c_type(&ty)));
                    tmp
                };
                self.begin_call();
                let (binding, flag) = self.bind_local(&cname, &ty, &mut binds);
                cleanups.extend(self.cleanup_scopes.pop().unwrap().cleanups);
                if local.is_some() {
                    let v = self.scopes.last_mut().unwrap().get_mut(&name).unwrap();
                    v.c_name = binding;
                    v.drop_skip_var = flag;
                }
            }
        }
        Ok((cond, binds, cleanups))
    }

    fn emit_pattern_match(
        &mut self,
        sv: &str,
        st: &Ty,
        pat: &Pattern,
    ) -> Result<(String, String), String> {
        match pat {
            Pattern::Wildcard => Ok(("true".to_string(), String::new())),
            Pattern::Int(_) if matches!(st, Ty::Opaque(_)) => Err(format!("integer pattern cannot match {:?}", st)),
            Pattern::Int(v) => Ok((format!("({} == {})", sv, int_literal(*v)), String::new())),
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
                        drop_skip_var: String::new(),
                    },
                );
                Ok(("true".to_string(), format!("{} {} = {};\n", ct, vn, sv)))
            }
            Pattern::Some(b) => {
                let inner = match st {
                    Ty::Option(i) => (**i).clone(),
                    _ => Ty::Int,
                };
                if b == "_" {
                    return Ok((Self::option_test(sv, &inner), String::new()));
                }
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                let ct = self.c_type(&inner);
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: inner.clone(),
                        is_mut: false,
                        is_ptr: false,
                        drop_skip_var: String::new(),
                    },
                );
                Ok((Self::option_test(sv, &inner), format!("{} {} = {};\n", ct, vn, Self::option_value(sv, &inner))))
            }
            Pattern::None => match st {
                Ty::Option(inner) => Ok((format!("(!{})", Self::option_test(sv, inner)), String::new())),
                _ => Err("None pattern requires an Option".to_string()),
            },
            Pattern::Ok(b) => {
                let inner = match st {
                    Ty::Result(i) => (**i).clone(),
                    _ => Ty::Int,
                };
                if b == "_" {
                    return Ok((format!("{}.is_ok", sv), String::new()));
                }
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                let ct = self.c_type(&inner);
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: inner,
                        is_mut: false,
                        is_ptr: false,
                        drop_skip_var: String::new(),
                    },
                );
                Ok((format!("{}.is_ok", sv), format!("{} {} = {}.ok;\n", ct, vn, sv)))
            }
            Pattern::Err(b) => {
                if b == "_" {
                    return Ok((format!("(!{}.is_ok)", sv), String::new()));
                }
                let vn = format!("v_{}_{}", sanitize_c_ident(b), self.next_tmp());
                self.scopes.last_mut().unwrap().insert(
                    b.clone(),
                    LocalVar {
                        c_name: vn.clone(),
                        ty: Ty::Err,
                        is_mut: false,
                        is_ptr: false,
                        drop_skip_var: String::new(),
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
                                            drop_skip_var: String::new(),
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
                if let Some((cn, TypeKind::Struct)) = self.type_lookup.get(&(target_mod, s_part.to_string())) {
                    return Ok(cn.clone());
                }
            }
        }
        if let Some((cn, TypeKind::Struct)) = self.type_lookup.get(&(self.cur_mod, name.to_string())) {
            return Ok(cn.clone());
        }
        Err(format!("unknown struct '{}'", name))
    }

    fn val_to_str_expr(&self, expr_c: &str, ty: &Ty) -> String {
        match ty {
            Ty::Str | Ty::Bytes => expr_c.to_string(),
            Ty::Int | Ty::U16 | Ty::U32 => format!("keel_str_from_int((int64_t)({}))", expr_c),
            Ty::U64 => format!("keel_str_from_u128((KeelU128)({}))", expr_c),
            Ty::U128 => format!("keel_str_from_u128({})", expr_c),
            Ty::Float => format!("keel_str_from_float({})", expr_c),
            Ty::Bool => format!("keel_str_from_bool({})", expr_c),
            Ty::Byte => format!("keel_str_from_byte({})", expr_c),
            Ty::Err => format!("({}).public_msg", expr_c),
            Ty::Newtype(cn) => {
                let base = self.newtype_base(cn);
                self.val_to_str_expr(expr_c, &base)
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

    fn emit_map_key(&mut self, args: &[CallArg], key_ty: &Ty) -> Result<(String, String), String> {
        let arg = args.first().ok_or("missing collection key")?;
        let (pre, value, ty) = self.emit_expr(&arg.value, Some(key_ty))?;
        if ty != *key_ty { return Err(format!("expected collection key {:?}, got {:?}", key_ty, ty)); }
        Ok((pre, value))
    }

    fn pack_map_val(&mut self, pre: &mut String, vc: &str, vt: &Ty) -> String {
        match vt {
            Ty::Int | Ty::U16 | Ty::U32 | Ty::U64 | Ty::Bool | Ty::Byte | Ty::Unit => format!("(int64_t)({})", vc),
            _ => {
                let ct = self.c_type(vt);
                let bv = format!("__mb_{}", self.next_tmp());
                let alloc = if self.has_ownership(vt) {
                    let hook = self.ownership_hook(vt, "drop");
                    format!("keel_map_value_alloc(sizeof({}), {})", ct, hook)
                } else { format!("keel_alloc(sizeof({}))", ct) };
                pre.push_str(&format!("{} *{} = {};\n*{} = {};\n", ct, bv, alloc, bv, vc));
                format!("(int64_t)(intptr_t){}", bv)
            }
        }
    }

    fn unpack_map_val(&mut self, raw_var: &str, vt: &Ty) -> String {
        match vt {
            Ty::Int | Ty::Unit => raw_var.to_string(),
            Ty::Bool => format!("({} != 0)", raw_var),
            Ty::Byte => format!("((uint8_t){})", raw_var),
            Ty::U16 => format!("((uint16_t){})", raw_var),
            Ty::U32 => format!("((uint32_t){})", raw_var),
            Ty::U64 => format!("((uint64_t){})", raw_var),
            _ => {
                let ct = self.c_type(vt);
                format!("(*({} *)(intptr_t){})", ct, raw_var)
            }
        }
    }
}

fn contains_opaque(ty: &Ty) -> bool {
    match ty {
        Ty::Opaque(_) => true,
        Ty::List(t) | Ty::Map(t, _) | Ty::Option(t) | Ty::Result(t) | Ty::Boxed(t)
        | Ty::Protected(_, t) | Ty::Shared(t) | Ty::Own(t) | Ty::Weak(t) | Ty::Vec(t) | Ty::HeapMap(t, _) | Ty::HeapSet(t) => contains_opaque(t),
        Ty::Tuple(ts) => ts.iter().any(contains_opaque),
        Ty::Fn(ps, ret) => ps.iter().any(contains_opaque) || contains_opaque(ret),
        _ => false,
    }
}

fn int_literal(value: i64) -> String {
    if value == i64::MIN {
        "INT64_MIN".to_string()
    } else {
        format!("{}LL", value)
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
