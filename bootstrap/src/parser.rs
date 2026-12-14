use crate::ast::*;
use crate::token::{lex, InterpChunk, Token, TokenKind};

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    allow_struct_lit: bool,
}

pub fn parse_module(src: &str, path: &str) -> Result<ModuleFile, String> {
    let tokens = lex(src)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        allow_struct_lit: true,
    };
    p.parse_file(path)
}

pub fn parse_expr_str(src: &str) -> Result<Expr, String> {
    let tokens = lex(src)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        allow_struct_lit: true,
    };
    p.parse_expr()
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or_else(|| self.tokens.last().unwrap())
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .unwrap_or_else(|| self.tokens.last().unwrap())
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn check(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(&self.peek().kind) == std::mem::discriminant(kind)
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind, msg: &str) -> Result<Token, String> {
        if self.check(kind) {
            Ok(self.bump())
        } else {
            let t = self.peek();
            Err(format!("{}:{}: expected {}, found {:?}", t.line, t.col, msg, t.kind))
        }
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::Ident(s) => {
                self.bump();
                Ok(s)
            }
            _ => Err(format!("{}:{}: expected identifier, found {:?}", t.line, t.col, t.kind)),
        }
    }

    fn skip_semis(&mut self) {
        while self.eat(&TokenKind::Semi) {}
    }

    fn parse_file(&mut self, path: &str) -> Result<ModuleFile, String> {
        let mut mod_name = std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string();

        if self.eat(&TokenKind::Module) {
            mod_name = self.expect_ident()?;
            while self.eat(&TokenKind::Dot) {
                let part = self.expect_ident()?;
                mod_name.push('.');
                mod_name.push_str(&part);
            }
            self.skip_semis();
        }

        let mut imports = Vec::new();
        let mut items = Vec::new();

        while !self.check(&TokenKind::Eof) {
            self.skip_semis();
            if self.check(&TokenKind::Eof) {
                break;
            }
            if self.check(&TokenKind::Import) {
                imports.push(self.parse_import()?);
            } else {
                items.push(self.parse_item()?);
            }
        }

        Ok(ModuleFile {
            name: mod_name,
            path: path.to_string(),
            imports,
            items,
        })
    }

    fn parse_import(&mut self) -> Result<ImportDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Import, "'import'")?;
        let mut path = vec![self.expect_ident()?];
        let mut symbols = Vec::new();
        let mut alias = None;

        while self.eat(&TokenKind::Dot) {
            if self.eat(&TokenKind::LBrace) {
                while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                    symbols.push(self.expect_ident()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                break;
            } else {
                path.push(self.expect_ident()?);
            }
        }
        if self.eat(&TokenKind::As) {
            alias = Some(self.expect_ident()?);
        }
        self.skip_semis();
        Ok(ImportDecl {
            path,
            alias,
            symbols,
            line,
        })
    }

    fn parse_item(&mut self) -> Result<Item, String> {
        let (is_pub, attrs) = self.parse_item_prefix()?;
        let t = self.peek().clone();
        match &t.kind {
            TokenKind::Fn => Ok(Item::Fn(self.parse_fn(is_pub, attrs)?)),
            TokenKind::Struct => Ok(Item::Struct(self.parse_struct(is_pub, attrs)?)),
            TokenKind::Enum => Ok(Item::Enum(self.parse_enum(is_pub)?)),
            TokenKind::Capability => Ok(Item::Capability(self.parse_capability(is_pub)?)),
            TokenKind::Impl => Ok(Item::Impl(self.parse_impl()?)),
            TokenKind::Extern => Ok(Item::ExternFn(self.parse_extern_fn(is_pub, attrs)?)),
            TokenKind::Test => Ok(Item::Test(self.parse_test()?)),
            TokenKind::Let => Ok(Item::Const(self.parse_const(is_pub)?)),
            TokenKind::Ident(s) if s == "const" => {
                self.bump();
                Ok(Item::Const(self.parse_const_after_kw(is_pub, t.line)?))
            }
            TokenKind::Opaque => {
                self.bump();
                self.expect(&TokenKind::Type, "'type'")?;
                let name = self.expect_ident()?;
                self.skip_semis();
                Ok(Item::OpaqueType(OpaqueTypeDecl { is_pub, name }))
            }
            TokenKind::Type => {
                self.bump();
                let name = self.expect_ident()?;
                self.expect(&TokenKind::Eq, "'='")?;
                let target = self.parse_type()?;
                self.skip_semis();
                Ok(Item::TypeAlias(TypeAliasDecl {
                    is_pub,
                    name,
                    target,
                    line: t.line,
                }))
            }
            _ => Err(format!(
                "{}:{}: unexpected token at top level: {:?}",
                t.line, t.col, t.kind
            )),
        }
    }

    fn parse_const(&mut self, is_pub: bool) -> Result<ConstDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Let, "'let'")?;
        self.parse_const_after_kw(is_pub, line)
    }

    fn parse_const_after_kw(&mut self, is_pub: bool, line: usize) -> Result<ConstDecl, String> {
        let name = self.expect_ident()?;
        self.expect(&TokenKind::Colon, "':'")?;
        let ty = self.parse_type()?;
        self.expect(&TokenKind::Eq, "'='")?;
        let value = self.parse_expr()?;
        self.skip_semis();
        Ok(ConstDecl {
            is_pub,
            name,
            ty,
            value,
            line,
        })
    }

    fn parse_extern_fn(&mut self, is_pub: bool, attrs: Vec<Attr>) -> Result<ExternFnDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Extern, "'extern'")?;
        let abi = match self.peek().kind.clone() {
            TokenKind::Str(s) => {
                self.bump();
                s
            }
            _ => "C".to_string(),
        };
        let _ = abi;
        self.expect(&TokenKind::Fn, "'fn'")?;
        let name = self.expect_ident()?;
        let params = self.parse_params()?;
        let ret_ty = if self.eat(&TokenKind::Arrow) {
            self.parse_type()?
        } else {
            TypeExpr::Unit
        };
        let c_name = if self.eat(&TokenKind::Eq) {
            match self.bump().kind {
                TokenKind::Str(s) => s,
                other => return Err(format!("{}: expected C symbol string, found {:?}", line, other)),
            }
        } else {
            name.clone()
        };
        self.skip_semis();
        Ok(ExternFnDecl {
            is_pub,
            attrs,
            name,
            c_name,
            params,
            ret_ty,
            line,
        })
    }

    fn parse_fn(&mut self, is_pub: bool, attrs: Vec<Attr>) -> Result<FnDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Fn, "'fn'")?;
        let name = self.expect_ident()?;
        let mut type_params = Vec::new();
        if self.eat(&TokenKind::LBracket) {
            while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                type_params.push(self.expect_ident()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBracket, "']'")?;
        }
        let params = self.parse_params()?;
        let mut ret_ty = TypeExpr::Unit;
        let mut err_union = Vec::new();
        if self.eat(&TokenKind::Arrow) {
            ret_ty = self.parse_type()?;
            if self.eat(&TokenKind::Bang) {
                err_union = self.parse_err_union()?;
            }
        } else if self.eat(&TokenKind::Bang) {
            err_union = self.parse_err_union()?;
        }
        let body = self.parse_block()?;
        Ok(FnDecl {
            is_pub,
            attrs,
            name,
            type_params,
            params,
            ret_ty,
            err_union,
            body,
            line,
        })
    }

    fn parse_err_union(&mut self) -> Result<Vec<String>, String> {
        let mut errs = Vec::new();
        loop {
            let mut name = self.expect_ident()?;
            while self.eat(&TokenKind::Dot) {
                let part = self.expect_ident()?;
                name.push('.');
                name.push_str(&part);
            }
            errs.push(name);
            if !self.eat(&TokenKind::Pipe) {
                break;
            }
        }
        Ok(errs)
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, String> {
        self.expect(&TokenKind::LParen, "'('")?;
        let mut params = Vec::new();
        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
            let is_inout = self.eat(&TokenKind::Inout);
            let is_mut = is_inout || self.eat(&TokenKind::Mut);
            let name = self.expect_ident()?;
            let ty = if name == "self" && !self.check(&TokenKind::Colon) {
                TypeExpr::Named("Self".to_string(), vec![])
            } else {
                self.expect(&TokenKind::Colon, "':'")?;
                self.parse_type()?
            };
            params.push(Param { name, ty, is_mut, is_inout });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        Ok(params)
    }

    fn parse_item_prefix(&mut self) -> Result<(bool, Vec<Attr>), String> {
        let mut attrs = self.parse_attrs()?;
        let is_pub = self.eat(&TokenKind::Pub);
        if is_pub {
            attrs.extend(self.parse_attrs()?);
        }
        Ok((is_pub, attrs))
    }

    fn parse_attrs(&mut self) -> Result<Vec<Attr>, String> {
        let mut attrs = Vec::new();
        while self.eat(&TokenKind::At) {
            let name = if self.eat(&TokenKind::Unsafe) {
                "unsafe".to_string()
            } else {
                self.expect_ident()?
            };
            let mut args = Vec::new();
            if self.eat(&TokenKind::LParen) {
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    // Handle range a..=b inside @range(...)
                    let expr = self.parse_expr()?;
                    if self.eat(&TokenKind::DotDotEq) || self.eat(&TokenKind::DotDot) {
                        let hi = self.parse_expr()?;
                        args.push(expr);
                        args.push(hi);
                    } else {
                        args.push(expr);
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "')'")?;
            }
            attrs.push(Attr { name, args });
        }
        Ok(attrs)
    }

    fn parse_field_list(&mut self) -> Result<Vec<FieldDecl>, String> {
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut fields = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let mut attrs = self.parse_attrs()?;
            let _ = self.eat(&TokenKind::Pub);
            let name = self.expect_ident()?;
            self.expect(&TokenKind::Colon, "':'")?;
            let ty = self.parse_type()?;
            let post_attrs = self.parse_attrs()?;
            attrs.extend(post_attrs);
            let default = if self.eat(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            fields.push(FieldDecl {
                name,
                ty,
                attrs,
                default,
            });
            self.eat(&TokenKind::Comma);
            self.eat(&TokenKind::Semi);
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(fields)
    }

    fn parse_struct(&mut self, is_pub: bool, attrs: Vec<Attr>) -> Result<StructDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Struct, "'struct'")?;
        let name = self.expect_ident()?;
        let fields = self.parse_field_list()?;
        Ok(StructDecl {
            is_pub,
            attrs,
            name,
            fields,
            line,
        })
    }

    fn parse_enum(&mut self, is_pub: bool) -> Result<EnumDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Enum, "'enum'")?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut variants = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let attrs = self.parse_attrs()?;
            let vname = self.expect_ident()?;
            let mut fields = Vec::new();
            if self.eat(&TokenKind::LParen) {
                let mut idx = 0usize;
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    let fattrs = self.parse_attrs()?;
                    // Either `name: Type` or positional `Type`
                    let is_named = matches!(self.peek().kind, TokenKind::Ident(_))
                        && matches!(self.peek_at(1).kind, TokenKind::Colon);
                    let (fname, fty) = if is_named {
                        let fn_name = self.expect_ident()?;
                        self.expect(&TokenKind::Colon, "':'")?;
                        (fn_name, self.parse_type()?)
                    } else {
                        let ty = self.parse_type()?;
                        (format!("_{}", idx), ty)
                    };
                    idx += 1;
                    fields.push(FieldDecl {
                        name: fname,
                        ty: fty,
                        attrs: fattrs,
                        default: None,
                    });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "')'")?;
            }
            variants.push(VariantDecl {
                name: vname,
                fields,
                attrs,
            });
            self.eat(&TokenKind::Comma);
            self.eat(&TokenKind::Semi);
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(EnumDecl {
            is_pub,
            name,
            variants,
            line,
        })
    }

    fn parse_capability(&mut self, is_pub: bool) -> Result<CapDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Capability, "'capability'")?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::Colon, "':'")?;
        let ty = self.parse_type()?;
        self.skip_semis();
        Ok(CapDecl {
            is_pub,
            name,
            ty,
            line,
        })
    }

    fn parse_impl(&mut self) -> Result<ImplDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Impl, "'impl'")?;
        let target = self.expect_ident()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut methods = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let (is_pub, attrs) = self.parse_item_prefix()?;
            methods.push(self.parse_fn(is_pub, attrs)?);
            self.skip_semis();
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(ImplDecl {
            target,
            methods,
            line,
        })
    }

    fn parse_test(&mut self) -> Result<TestDecl, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Test, "'test'")?;
        let name = match self.bump().kind {
            TokenKind::Str(s) => s,
            other => return Err(format!("{}: expected test name string, found {:?}", line, other)),
        };
        let body = self.parse_block()?;
        Ok(TestDecl { name, body, line })
    }

    fn parse_type(&mut self) -> Result<TypeExpr, String> {
        if self.eat(&TokenKind::LParen) {
            if self.eat(&TokenKind::RParen) {
                return Ok(TypeExpr::Unit);
            }
            let first = self.parse_type()?;
            if self.eat(&TokenKind::Comma) {
                let mut elems = vec![first];
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    elems.push(self.parse_type()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "')'")?;
                let mut ty = TypeExpr::Tuple(elems);
                if self.eat(&TokenKind::Question) {
                    ty = TypeExpr::Option(Box::new(ty));
                }
                return Ok(ty);
            }
            self.expect(&TokenKind::RParen, "')'")?;
            return Ok(first);
        }
        if self.eat(&TokenKind::Fn) {
            self.expect(&TokenKind::LParen, "'('")?;
            let mut params = Vec::new();
            while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                params.push(self.parse_type()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen, "')'")?;
            let ret = if self.eat(&TokenKind::Arrow) {
                self.parse_type()?
            } else {
                TypeExpr::Unit
            };
            return Ok(TypeExpr::Fn(params, Box::new(ret)));
        }

        let mut name = self.expect_ident()?;
        while self.eat(&TokenKind::Dot) {
            let part = self.expect_ident()?;
            name.push('.');
            name.push_str(&part);
        }

        let mut args = Vec::new();
        if self.eat(&TokenKind::LBracket) {
            while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                args.push(self.parse_type()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBracket, "']'")?;
        }

        if matches!(name.as_str(), "SharedVec" | "SharedMap" | "SharedIntMap" | "SharedSet") {
            return Err(format!("{} has been replaced by Vec, HeapMap, or HeapSet", name));
        }
        let mut ty = if name == "Unit" {
            TypeExpr::Unit
        } else if name == "Option" && args.len() == 1 {
            TypeExpr::Option(Box::new(args.remove(0)))
        } else if name == "Result" && args.len() == 2 {
            let ok_t = args.remove(0);
            let err_t = args.remove(0);
            let err_name = match err_t {
                TypeExpr::Named(n, _) => n,
                _ => "Err".to_string(),
            };
            TypeExpr::Result(Box::new(ok_t), vec![err_name])
        } else {
            TypeExpr::Named(name, args)
        };

        if self.eat(&TokenKind::Question) {
            ty = TypeExpr::Option(Box::new(ty));
        }

        Ok(ty)
    }

    fn parse_block(&mut self) -> Result<Block, String> {
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        let mut tail = None;

        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            self.skip_semis();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let stmt = self.parse_stmt()?;
            let had_semi = self.eat(&TokenKind::Semi);
            self.skip_semis();
            if self.check(&TokenKind::RBrace) && !had_semi {
                if let Stmt::Expr(e) = stmt {
                    tail = Some(Box::new(e));
                    break;
                }
            }
            stmts.push(stmt);
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Block { stmts, tail })
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.peek().line;
        match self.peek().kind {
            TokenKind::Let => {
                self.bump();
                if self.eat(&TokenKind::LParen) {
                    let mut names = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        names.push(self.expect_ident()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.expect(&TokenKind::Eq, "'='")?;
                    let value = self.parse_expr()?;
                    return Ok(Stmt::LetTuple { names, value, line });
                }
                let is_mut = self.eat(&TokenKind::Mut);
                let name = self.expect_ident()?;
                let ty = if self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq, "'='")?;
                let value = self.parse_expr()?;
                Ok(Stmt::Let {
                    name,
                    is_mut,
                    ty,
                    value,
                    line,
                })
            }
            TokenKind::Return => {
                self.bump();
                if self.check(&TokenKind::RBrace)
                    || self.check(&TokenKind::Semi)
                    || self.check(&TokenKind::Eof)
                {
                    Ok(Stmt::Return(None, line))
                } else {
                    Ok(Stmt::Return(Some(self.parse_expr()?), line))
                }
            }
            TokenKind::Break => {
                self.bump();
                Ok(Stmt::Break(line))
            }
            TokenKind::Continue => {
                self.bump();
                Ok(Stmt::Continue(line))
            }
            TokenKind::While => {
                self.bump();
                if self.eat(&TokenKind::Let) {
                    let pat = self.parse_pattern()?;
                    self.expect(&TokenKind::Eq, "'='")?;
                    let prev = self.allow_struct_lit;
                    self.allow_struct_lit = false;
                    let scrutinee = self.parse_expr()?;
                    self.allow_struct_lit = prev;
                    let body = self.parse_block()?;
                    return Ok(Stmt::WhileLet {
                        pat,
                        scrutinee,
                        body,
                        line,
                    });
                }
                let prev = self.allow_struct_lit;
                self.allow_struct_lit = false;
                let cond = self.parse_expr()?;
                self.allow_struct_lit = prev;
                let body = self.parse_block()?;
                Ok(Stmt::While { cond, body, line })
            }
            TokenKind::For => {
                self.bump();
                if self.eat(&TokenKind::LParen) {
                    let mut tuple_vars = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        tuple_vars.push(self.expect_ident()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.expect(&TokenKind::In, "'in'")?;
                    let prev = self.allow_struct_lit;
                    self.allow_struct_lit = false;
                    let iter = self.parse_expr()?;
                    self.allow_struct_lit = prev;
                    let body = self.parse_block()?;
                    return Ok(Stmt::ForIn {
                        var: String::new(),
                        tuple_vars,
                        iter,
                        body,
                        line,
                    });
                }
                let var = self.expect_ident()?;
                self.expect(&TokenKind::In, "'in'")?;
                let prev = self.allow_struct_lit;
                self.allow_struct_lit = false;
                let start = self.parse_expr()?;
                if self.eat(&TokenKind::DotDotEq) {
                    let end = self.parse_expr()?;
                    self.allow_struct_lit = prev;
                    let body = self.parse_block()?;
                    Ok(Stmt::ForRange {
                        var,
                        start,
                        end,
                        inclusive: true,
                        body,
                        line,
                    })
                } else if self.eat(&TokenKind::DotDot) {
                    let end = self.parse_expr()?;
                    self.allow_struct_lit = prev;
                    let body = self.parse_block()?;
                    Ok(Stmt::ForRange {
                        var,
                        start,
                        end,
                        inclusive: false,
                        body,
                        line,
                    })
                } else {
                    self.allow_struct_lit = prev;
                    let body = self.parse_block()?;
                    Ok(Stmt::ForIn {
                        var,
                        tuple_vars: Vec::new(),
                        iter: start,
                        body,
                        line,
                    })
                }
            }
            TokenKind::Defer => {
                self.bump();
                let body = self.parse_expr()?;
                Ok(Stmt::Defer { body, line })
            }
            _ => {
                let expr = self.parse_expr()?;
                let assign_op = match self.peek().kind {
                    TokenKind::Eq => Some(AssignOp::Set),
                    TokenKind::PlusEq => Some(AssignOp::Add),
                    TokenKind::MinusEq => Some(AssignOp::Sub),
                    TokenKind::StarEq => Some(AssignOp::Mul),
                    TokenKind::SlashEq => Some(AssignOp::Div),
                    _ => None,
                };
                if let Some(op) = assign_op {
                    self.bump();
                    let val = self.parse_expr()?;
                    Ok(Stmt::Assign {
                        target: expr,
                        op,
                        value: val,
                        line,
                    })
                } else {
                    Ok(Stmt::Expr(expr))
                }
            }
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_catch_coalesce()
    }

    fn parse_catch_coalesce(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_or()?;
        loop {
            if self.eat(&TokenKind::QuestionQuestion) {
                let line = self.peek().line;
                let rhs = self.parse_or()?;
                lhs = Expr::Coalesce {
                    left: Box::new(lhs),
                    right: Box::new(rhs),
                    line,
                };
            } else if self.eat(&TokenKind::Catch) {
                let line = self.peek().line;
                self.expect(&TokenKind::LBrace, "'{'")?;
                // Supports `catch { e => ... }` or `catch { ... }`
                let err_var = if matches!(self.peek().kind, TokenKind::Ident(_))
                    && matches!(self.peek_at(1).kind, TokenKind::FatArrow)
                {
                    let v = self.expect_ident()?;
                    self.bump(); // =>
                    v
                } else {
                    "err".to_string()
                };
                let mut stmts = Vec::new();
                let mut tail = None;
                while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                    self.skip_semis();
                    if self.check(&TokenKind::RBrace) {
                        break;
                    }
                    let stmt = self.parse_stmt()?;
                    let had_semi = self.eat(&TokenKind::Semi);
                    self.skip_semis();
                    if self.check(&TokenKind::RBrace) && !had_semi {
                        if let Stmt::Expr(e) = stmt {
                            tail = Some(Box::new(e));
                            break;
                        }
                    }
                    stmts.push(stmt);
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                lhs = Expr::Catch {
                    expr: Box::new(lhs),
                    err_var,
                    body: Block { stmts, tail },
                    line,
                };
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_and()?;
        while self.eat(&TokenKind::PipePipe) || self.eat(&TokenKind::Or) {
            let line = self.peek().line;
            let rhs = self.parse_and()?;
            lhs = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_bit_or()?;
        while self.eat(&TokenKind::AmpAmp) || self.eat(&TokenKind::And) {
            let line = self.peek().line;
            let rhs = self.parse_bit_or()?;
            lhs = Expr::Binary {
                op: BinOp::And,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_bit_or(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_bit_xor()?;
        while self.eat(&TokenKind::Pipe) {
            let line = self.peek().line;
            let rhs = self.parse_bit_xor()?;
            lhs = Expr::Binary {
                op: BinOp::BitOr,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_bit_xor(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_bit_and()?;
        while self.eat(&TokenKind::BitXor) {
            let line = self.peek().line;
            let rhs = self.parse_bit_and()?;
            lhs = Expr::Binary {
                op: BinOp::BitXor,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_bit_and(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_eq()?;
        while self.eat(&TokenKind::BitAnd) {
            let line = self.peek().line;
            let rhs = self.parse_eq()?;
            lhs = Expr::Binary {
                op: BinOp::BitAnd,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_cmp()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::EqEq => BinOp::Eq,
                TokenKind::BangEq => BinOp::Ne,
                _ => break,
            };
            let line = self.bump().line;
            let rhs = self.parse_cmp()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_shift()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Lt => BinOp::Lt,
                TokenKind::LtEq => BinOp::Le,
                TokenKind::Gt => BinOp::Gt,
                TokenKind::GtEq => BinOp::Ge,
                _ => break,
            };
            let line = self.bump().line;
            let rhs = self.parse_shift()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_shift(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Shl => BinOp::Shl,
                TokenKind::Shr => BinOp::Shr,
                _ => break,
            };
            let line = self.bump().line;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            let line = self.bump().line;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => break,
            };
            let line = self.bump().line;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
                line,
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        let line = self.peek().line;
        if !matches!(self.peek_at(1).kind, TokenKind::IntMinMagnitude) && self.eat(&TokenKind::Minus) {
            let e = self.parse_unary()?;
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(e),
                line,
            });
        }
        if self.eat(&TokenKind::Bang) || self.eat(&TokenKind::Not) {
            let e = self.parse_unary()?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(e),
                line,
            });
        }
        if self.eat(&TokenKind::Inout) {
            let e = self.parse_postfix()?;
            return Ok(Expr::Inout {
                expr: Box::new(e),
                line,
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            let prev_line = if self.pos > 0 { self.tokens[self.pos - 1].line } else { 0 };
            let line = self.peek().line;
            if line == prev_line && self.eat(&TokenKind::LParen) {
                let mut args = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                    let is_named = matches!(self.peek().kind, TokenKind::Ident(_))
                        && matches!(self.peek_at(1).kind, TokenKind::Colon);
                    let (name, value) = if is_named {
                        let n = self.expect_ident()?;
                        self.bump(); // :
                        (Some(n), self.parse_expr()?)
                    } else {
                        (None, self.parse_expr()?)
                    };
                    args.push(CallArg { name, value });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "')'")?;
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args,
                    line,
                };
            } else if self.eat(&TokenKind::Dot) {
                let field = if let TokenKind::Int(n) = self.peek().kind {
                    self.bump();
                    n.to_string()
                } else {
                    self.expect_ident()?
                };
                expr = Expr::Field {
                    obj: Box::new(expr),
                    field,
                    line,
                };
            } else if line == prev_line && self.eat(&TokenKind::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(&TokenKind::RBracket, "']'")?;
                expr = Expr::Index {
                    obj: Box::new(expr),
                    idx: Box::new(idx),
                    line,
                };
            } else if self.eat(&TokenKind::Question) {
                expr = Expr::Try {
                    expr: Box::new(expr),
                    line,
                };
            } else if self.eat(&TokenKind::As) {
                let ty = self.parse_type()?;
                expr = Expr::Cast {
                    expr: Box::new(expr),
                    ty,
                    line,
                };
            } else if self.allow_struct_lit && self.check(&TokenKind::LBrace) {
                // Struct literal on PascalCase ident or qualified Type: Foo { ... } or mod.Foo { ... }
                let type_name = match &expr {
                    Expr::Ident(n, _) if n.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) => {
                        Some(n.clone())
                    }
                    Expr::Field { obj, field, .. }
                        if field.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) =>
                    {
                        if let Expr::Ident(m, _) = obj.as_ref() {
                            Some(format!("{}.{}", m, field))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(sname) = type_name {
                    self.bump(); // {
                    let mut fields = Vec::new();
                    while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
                        let fname = self.expect_ident()?;
                        let fval = if self.eat(&TokenKind::Colon) {
                            self.parse_expr()?
                        } else {
                            Expr::Ident(fname.clone(), line)
                        };
                        fields.push((fname, fval));
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RBrace, "'}'")?;
                    expr = Expr::StructLit {
                        name: sname,
                        fields,
                        line,
                    };
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::Minus if matches!(self.peek_at(1).kind, TokenKind::IntMinMagnitude) => {
                self.bump();
                self.bump();
                Ok(Expr::Int(i64::MIN))
            }
            TokenKind::IntMinMagnitude => Err(format!("{}:{}: integer literal out of range", t.line, t.col)),
            TokenKind::Int(v) => {
                self.bump();
                Ok(Expr::Int(v))
            }
            TokenKind::Float(v) => {
                self.bump();
                Ok(Expr::Float(v))
            }
            TokenKind::True => {
                self.bump();
                Ok(Expr::Bool(true))
            }
            TokenKind::False => {
                self.bump();
                Ok(Expr::Bool(false))
            }
            TokenKind::Str(s) => {
                self.bump();
                Ok(Expr::Str(s))
            }
            TokenKind::InterpStr(chunks) => {
                self.bump();
                let mut parts = Vec::new();
                for ch in chunks {
                    match ch {
                        InterpChunk::Lit(s) => parts.push(ExprInterpPart::Lit(s)),
                        InterpChunk::Expr(es) => {
                            let e = parse_expr_str(&es)?;
                            parts.push(ExprInterpPart::Expr(e));
                        }
                    }
                }
                Ok(Expr::InterpStr(parts))
            }
            TokenKind::Ident(s) => {
                self.bump();
                Ok(Expr::Ident(s, t.line))
            }
            TokenKind::LParen => {
                self.bump();
                if self.eat(&TokenKind::RParen) {
                    return Ok(Expr::Unit);
                }
                let prev = self.allow_struct_lit;
                self.allow_struct_lit = true;
                let e = self.parse_expr()?;
                if self.eat(&TokenKind::Comma) {
                    let mut elems = vec![e];
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        elems.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.allow_struct_lit = prev;
                    self.expect(&TokenKind::RParen, "')'")?;
                    return Ok(Expr::TupleLit { elems, line: t.line });
                }
                self.allow_struct_lit = prev;
                self.expect(&TokenKind::RParen, "')'")?;
                Ok(e)
            }
            TokenKind::LBracket => {
                self.bump();
                let mut elems = Vec::new();
                let prev = self.allow_struct_lit;
                self.allow_struct_lit = true;
                while !self.check(&TokenKind::RBracket) && !self.check(&TokenKind::Eof) {
                    elems.push(self.parse_expr()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.allow_struct_lit = prev;
                self.expect(&TokenKind::RBracket, "']'")?;
                Ok(Expr::ListLit {
                    elems,
                    line: t.line,
                })
            }
            TokenKind::LBrace => Ok(Expr::Block(self.parse_block()?)),
            TokenKind::Unsafe => {
                self.bump();
                Ok(Expr::Unsafe(self.parse_block()?))
            }
            TokenKind::If => self.parse_if(),
            TokenKind::Match => self.parse_match(),
            TokenKind::With => self.parse_with(),
            TokenKind::Arena => {
                self.bump();
                let body = self.parse_block()?;
                Ok(Expr::Arena { body, line: t.line })
            }
            TokenKind::PipePipe => {
                self.bump();
                let body = self.parse_expr()?;
                Ok(Expr::Lambda {
                    params: vec![],
                    body: Box::new(body),
                    line: t.line,
                })
            }
            TokenKind::Pipe => {
                self.bump();
                let mut params = Vec::new();
                while !self.check(&TokenKind::Pipe) && !self.check(&TokenKind::Eof) {
                    let pname = self.expect_ident()?;
                    let pty = if self.eat(&TokenKind::Colon) {
                        Some(self.parse_type()?)
                    } else {
                        None
                    };
                    params.push((pname, pty));
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::Pipe, "'|'")?;
                let body = self.parse_expr()?;
                Ok(Expr::Lambda {
                    params,
                    body: Box::new(body),
                    line: t.line,
                })
            }
            _ => Err(format!(
                "{}:{}: unexpected token in expression: {:?}",
                t.line, t.col, t.kind
            )),
        }
    }

    fn parse_if(&mut self) -> Result<Expr, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::If, "'if'")?;
        if self.eat(&TokenKind::Let) {
            let pat = self.parse_pattern()?;
            self.expect(&TokenKind::Eq, "'='")?;
            let prev = self.allow_struct_lit;
            self.allow_struct_lit = false;
            let scrutinee = self.parse_expr()?;
            self.allow_struct_lit = prev;
            let then_blk = self.parse_block()?;
            let else_blk = if self.eat(&TokenKind::Else) {
                if self.check(&TokenKind::If) {
                    let nested = self.parse_if()?;
                    Some(Block {
                        stmts: vec![],
                        tail: Some(Box::new(nested)),
                    })
                } else {
                    Some(self.parse_block()?)
                }
            } else {
                None
            };
            return Ok(Expr::IfLet {
                pat,
                scrutinee: Box::new(scrutinee),
                then_blk,
                else_blk,
                line,
            });
        }
        let prev = self.allow_struct_lit;
        self.allow_struct_lit = false;
        let cond = self.parse_expr()?;
        self.allow_struct_lit = prev;
        let then_blk = self.parse_block()?;
        let else_blk = if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                let nested = self.parse_if()?;
                Some(Block {
                    stmts: vec![],
                    tail: Some(Box::new(nested)),
                })
            } else {
                Some(self.parse_block()?)
            }
        } else {
            None
        };
        Ok(Expr::If {
            cond: Box::new(cond),
            then_blk,
            else_blk,
            line,
        })
    }

    fn parse_match(&mut self) -> Result<Expr, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::Match, "'match'")?;
        let prev = self.allow_struct_lit;
        self.allow_struct_lit = false;
        let scrutinee = self.parse_expr()?;
        self.allow_struct_lit = prev;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut arms = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let pat = self.parse_pattern()?;
            self.expect(&TokenKind::FatArrow, "'=>'")?;
            let body = self.parse_expr()?;
            arms.push(MatchArm { pat, body });
            self.eat(&TokenKind::Comma);
            self.eat(&TokenKind::Semi);
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Expr::Match {
            scrutinee: Box::new(scrutinee),
            arms,
            line,
        })
    }

    fn parse_pattern(&mut self) -> Result<Pattern, String> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::Int(v) => {
                self.bump();
                Ok(Pattern::Int(v))
            }
            TokenKind::Minus => {
                self.bump();
                match self.bump().kind {
                    TokenKind::Int(v) => Ok(Pattern::Int(-v)),
                    TokenKind::IntMinMagnitude => Ok(Pattern::Int(i64::MIN)),
                    _ => Err(format!("{}: expected integer after '-' in pattern", t.line)),
                }
            }
            TokenKind::IntMinMagnitude => Err(format!("{}:{}: integer literal out of range", t.line, t.col)),
            TokenKind::True => {
                self.bump();
                Ok(Pattern::Bool(true))
            }
            TokenKind::False => {
                self.bump();
                Ok(Pattern::Bool(false))
            }
            TokenKind::Str(s) => {
                self.bump();
                Ok(Pattern::Str(s))
            }
            TokenKind::Ident(s) => {
                self.bump();
                if s == "_" {
                    return Ok(Pattern::Wildcard);
                }
                if s == "None" {
                    return Ok(Pattern::None);
                }
                if s == "Some" && self.eat(&TokenKind::LParen) {
                    let b = self.expect_ident()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    return Ok(Pattern::Some(b));
                }
                if s == "Ok" && self.eat(&TokenKind::LParen) {
                    let b = self.expect_ident()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    return Ok(Pattern::Ok(b));
                }
                if s == "Err" && self.eat(&TokenKind::LParen) {
                    let b = self.expect_ident()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    return Ok(Pattern::Err(b));
                }
                if self.eat(&TokenKind::Dot) {
                    let variant = self.expect_ident()?;
                    let mut bindings = Vec::new();
                    if self.eat(&TokenKind::LParen) {
                        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                            bindings.push(self.expect_ident()?);
                            if !self.eat(&TokenKind::Comma) {
                                break;
                            }
                        }
                        self.expect(&TokenKind::RParen, "')'")?;
                    }
                    return Ok(Pattern::Enum {
                        enum_name: Some(s),
                        variant,
                        bindings,
                    });
                }
                if self.eat(&TokenKind::LParen) {
                    let mut bindings = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
                        bindings.push(self.expect_ident()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    return Ok(Pattern::Enum {
                        enum_name: None,
                        variant: s,
                        bindings,
                    });
                }
                if s.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
                    Ok(Pattern::Enum {
                        enum_name: None,
                        variant: s,
                        bindings: vec![],
                    })
                } else {
                    Ok(Pattern::Ident(s))
                }
            }
            _ => Err(format!("{}:{}: unexpected pattern {:?}", t.line, t.col, t.kind)),
        }
    }

    fn parse_with(&mut self) -> Result<Expr, String> {
        let line = self.peek().line;
        self.expect(&TokenKind::With, "'with'")?;
        self.expect(&TokenKind::LParen, "'('")?;
        let mut bindings = Vec::new();
        while !self.check(&TokenKind::RParen) && !self.check(&TokenKind::Eof) {
            let mut cap = self.expect_ident()?;
            if self.eat(&TokenKind::Dot) {
                let sub = self.expect_ident()?;
                cap.push('.');
                cap.push_str(&sub);
            }
            self.expect(&TokenKind::Eq, "'='")?;
            let val = self.parse_expr()?;
            bindings.push((cap, val));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        let body = self.parse_block()?;
        Ok(Expr::With {
            bindings,
            body,
            line,
        })
    }
}
