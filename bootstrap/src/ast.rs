#[derive(Debug, Clone)]
pub struct ModuleFile {
    pub name: String,
    pub path: String,
    pub imports: Vec<ImportDecl>,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub path: Vec<String>,
    pub alias: Option<String>,
    pub symbols: Vec<String>, // empty = qualified module import
    pub line: usize,
}

#[derive(Debug, Clone)]
pub enum Item {
    Fn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    TypeAlias(TypeAliasDecl),
    OpaqueType(OpaqueTypeDecl),
    Capability(CapDecl),
    Impl(ImplDecl),
    ExternFn(ExternFnDecl),
    Test(TestDecl),
    Const(ConstDecl),
}

#[derive(Debug, Clone)]
pub struct TypeAliasDecl {
    pub is_pub: bool,
    pub name: String,
    pub target: TypeExpr,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct OpaqueTypeDecl {
    pub is_pub: bool,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct ConstDecl {
    pub is_pub: bool,
    pub name: String,
    pub ty: TypeExpr,
    pub value: Expr,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct FnDecl {
    pub is_pub: bool,
    pub attrs: Vec<Attr>,
    pub name: String,
    pub type_params: Vec<String>,
    pub params: Vec<Param>,
    pub ret_ty: TypeExpr,
    pub err_union: Vec<String>, // non-empty means fallible: T ! E1 | E2
    pub body: Block,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct ExternFnDecl {
    pub is_pub: bool,
    pub attrs: Vec<Attr>,
    pub name: String,
    pub c_name: String,
    pub params: Vec<Param>,
    pub ret_ty: TypeExpr,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty: TypeExpr,
    pub is_mut: bool,
    pub is_inout: bool,
}

#[derive(Debug, Clone)]
pub struct StructDecl {
    pub is_pub: bool,
    pub attrs: Vec<Attr>,
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct FieldDecl {
    pub name: String,
    pub ty: TypeExpr,
    pub attrs: Vec<Attr>,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct Attr {
    pub name: String,
    pub args: Vec<Expr>,
}

#[derive(Debug, Clone)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: String,
    pub variants: Vec<VariantDecl>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct VariantDecl {
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub attrs: Vec<Attr>,
}

#[derive(Debug, Clone)]
pub struct CapDecl {
    pub is_pub: bool,
    pub name: String,
    pub ty: TypeExpr,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct ImplDecl {
    pub target: String,
    pub methods: Vec<FnDecl>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct TestDecl {
    pub name: String,
    pub body: Block,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named(String, Vec<TypeExpr>), // e.g., Int, String, List[Int], Map[String, User], Secret[String], Box[Expr]
    Option(Box<TypeExpr>),
    Result(Box<TypeExpr>, Vec<String>),
    Fn(Vec<TypeExpr>, Box<TypeExpr>),
    Tuple(Vec<TypeExpr>),
    Unit,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Let {
        name: String,
        is_mut: bool,
        ty: Option<TypeExpr>,
        value: Expr,
        line: usize,
    },
    LetTuple {
        names: Vec<String>,
        value: Expr,
        line: usize,
    },
    Assign {
        target: Expr,
        op: AssignOp,
        value: Expr,
        line: usize,
    },
    Expr(Expr),
    Return(Option<Expr>, usize),
    Break(usize),
    Continue(usize),
    While {
        cond: Expr,
        body: Block,
        line: usize,
    },
    WhileLet {
        pat: Pattern,
        scrutinee: Expr,
        body: Block,
        line: usize,
    },
    ForRange {
        var: String,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Block,
        line: usize,
    },
    ForIn {
        var: String,
        tuple_vars: Vec<String>,
        iter: Expr,
        body: Block,
        line: usize,
    },
    Defer {
        body: Expr,
        line: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    InterpStr(Vec<ExprInterpPart>),
    Unit,
    Ident(String, usize),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        line: usize,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
        line: usize,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
        line: usize,
    },
    Field {
        obj: Box<Expr>,
        field: String,
        line: usize,
    },
    Index {
        obj: Box<Expr>,
        idx: Box<Expr>,
        line: usize,
    },
    StructLit {
        name: String,
        fields: Vec<(String, Expr)>,
        line: usize,
    },
    ListLit {
        elems: Vec<Expr>,
        line: usize,
    },
    TupleLit {
        elems: Vec<Expr>,
        line: usize,
    },
    MapLit {
        entries: Vec<(Expr, Expr)>,
        line: usize,
    },
    If {
        cond: Box<Expr>,
        then_blk: Block,
        else_blk: Option<Block>,
        line: usize,
    },
    IfLet {
        pat: Pattern,
        scrutinee: Box<Expr>,
        then_blk: Block,
        else_blk: Option<Block>,
        line: usize,
    },
    Arena {
        body: Block,
        line: usize,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
        line: usize,
    },
    Block(Block),
    Unsafe(Block),
    Try {
        expr: Box<Expr>,
        line: usize,
    },
    Catch {
        expr: Box<Expr>,
        err_var: String,
        body: Block,
        line: usize,
    },
    Coalesce {
        left: Box<Expr>,
        right: Box<Expr>,
        line: usize,
    },
    With {
        bindings: Vec<(String, Expr)>,
        body: Block,
        line: usize,
    },
    Lambda {
        params: Vec<(String, Option<TypeExpr>)>,
        body: Box<Expr>,
        line: usize,
    },
    Cast {
        expr: Box<Expr>,
        ty: TypeExpr,
        line: usize,
    },
    Inout {
        expr: Box<Expr>,
        line: usize,
    },
}

#[derive(Debug, Clone)]
pub enum ExprInterpPart {
    Lit(String),
    Expr(Expr),
}

#[derive(Debug, Clone)]
pub struct CallArg {
    pub name: Option<String>,
    pub value: Expr,
}

#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pat: Pattern,
    pub body: Expr,
}

#[derive(Debug, Clone)]
pub enum Pattern {
    Wildcard,
    Int(i64),
    Bool(bool),
    Str(String),
    Ident(String),
    Enum {
        enum_name: Option<String>,
        variant: String,
        bindings: Vec<String>,
    },
    Some(String),
    None,
    Ok(String),
    Err(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}
