use std::rc::Rc;

use ena::unify::{InPlaceUnificationTable, NoError, UnifyKey, UnifyValue};
use rustc_hash::FxHashMap;

use crate::{
    arena::{Arena, Id},
    bind::SymbolId,
};

pub type TypId = Id<Typ>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Typ {
    Never,
    Unknown(InferId, InferConstaint),
    Unit,
    Bool,
    F64,
    I64,
    U64,
    String,
    Named(NamedTy),
    TypeParam(SymbolId),
    Fn(FnTy),
    Tuple(Rc<[TypId]>),
    Array(TypId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FnTy {
    pub type_params: Rc<[TypId]>,
    pub params: Rc<[TypId]>,
    pub ret: TypId,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamedTy {
    pub name: SymbolId,
    pub type_params: Rc<[TypId]>,
}

pub struct TypeContext {
    arena: Arena<Typ>,
    infer: InPlaceUnificationTable<InferId>,
    interner: FxHashMap<Typ, TypId>,

    pub bool: TypId,
    pub f64: TypId,
    pub i64: TypId,
    pub u64: TypId,
    pub string: TypId,
    pub unit: TypId,
    pub never: TypId,
}

impl TypeContext {
    pub fn new() -> Self {
        let mut ctx = Self {
            arena: Arena::new(),
            infer: InPlaceUnificationTable::new(),
            interner: FxHashMap::default(),
            bool: TypId::MAX,
            f64: TypId::MAX,
            i64: TypId::MAX,
            u64: TypId::MAX,
            string: TypId::MAX,
            unit: TypId::MAX,
            never: TypId::MAX,
        };

        ctx.bool = ctx.intern(Typ::Bool);
        ctx.f64 = ctx.intern(Typ::F64);
        ctx.i64 = ctx.intern(Typ::I64);
        ctx.u64 = ctx.intern(Typ::U64);
        ctx.string = ctx.intern(Typ::String);
        ctx.unit = ctx.intern(Typ::Unit);
        ctx.never = ctx.intern(Typ::Never);

        ctx
    }

    pub fn tuple(&mut self, fields: Rc<[TypId]>) -> TypId {
        self.intern(Typ::Tuple(fields))
    }

    pub fn array(&mut self, element_typ: TypId) -> TypId {
        self.intern(Typ::Array(element_typ))
    }

    pub fn function(&mut self, type_params: Rc<[TypId]>, params: Rc<[TypId]>, ret: TypId) -> TypId {
        self.intern(Typ::Fn(FnTy {
            type_params,
            params,
            ret,
        }))
    }

    pub fn named(&mut self, name: SymbolId, type_params: Rc<[TypId]>) -> TypId {
        self.intern(Typ::Named(NamedTy { name, type_params }))
    }

    pub fn type_param(&mut self, name: SymbolId) -> TypId {
        self.intern(Typ::TypeParam(name))
    }

    pub fn fresh_var(&mut self) -> TypId {
        let var = self.infer.new_key(InferTy::Unknown);
        self.arena.alloc(Typ::Unknown(var, InferConstaint::Any))
    }

    pub fn fresh_int_var(&mut self) -> TypId {
        let var = self.infer.new_key(InferTy::Unknown);
        self.arena.alloc(Typ::Unknown(var, InferConstaint::Int))
    }

    pub fn get(&self, typ: TypId) -> &Typ {
        &self.arena[typ]
    }

    pub fn get_type_params(&mut self, typ: TypId) -> Option<Rc<[TypId]>> {
        match self.shallow_resolve(typ) {
            Typ::Fn(t) if !t.type_params.is_empty() => Some(t.type_params.clone()),
            Typ::Named(t) if !t.type_params.is_empty() => Some(t.type_params.clone()),
            _ => None,
        }
    }

    pub fn shallow_resolve(&mut self, typ: TypId) -> &Typ {
        let typ = self.resolve_var(typ);
        self.get(typ)
    }

    pub fn can_unify(&mut self, a: TypId, b: TypId) -> bool {
        let a = self.resolve_var(a);
        let b = self.resolve_var(b);
        if a == b {
            return true;
        }
        if self.arena[a] == self.arena[b] {
            return true;
        }
        match (self.arena[a].clone(), self.arena[b].clone()) {
            (Typ::Tuple(a), Typ::Tuple(b)) => self.can_unify_list(a, b),
            (Typ::Fn(a), Typ::Fn(b)) => {
                self.can_unify_list(a.params, b.params) && self.can_unify(a.ret, b.ret)
            }
            (Typ::Named(a), Typ::Named(b)) => {
                a.name == b.name && self.can_unify_list(a.type_params, b.type_params)
            }
            (Typ::Array(a), Typ::Array(b)) => self.can_unify(a, b),
            (Typ::Unknown(..), Typ::Unknown(..)) => true,
            (Typ::Unknown(_, constraint), known) | (known, Typ::Unknown(_, constraint)) => {
                match constraint {
                    InferConstaint::Any => true,
                    InferConstaint::Int => matches!(known, Typ::I64 | Typ::U64),
                }
            }
            _ => false,
        }
    }

    pub fn unify(&mut self, a: TypId, b: TypId) {
        if a == b {
            return;
        }
        if self.arena[a] == self.arena[b] {
            return;
        }
        match (
            self.shallow_resolve(a).clone(),
            self.shallow_resolve(b).clone(),
        ) {
            (Typ::Tuple(a), Typ::Tuple(b)) => self.unify_list(a, b),
            (Typ::Fn(a), Typ::Fn(b)) => {
                self.unify_list(a.params, b.params);
                self.unify(a.ret, b.ret)
            }
            (Typ::Named(a), Typ::Named(b)) => self.unify_list(a.type_params, b.type_params),
            (Typ::Array(a), Typ::Array(b)) => self.unify(a, b),
            (Typ::Unknown(a, ..), Typ::Unknown(b, ..)) => {
                self.infer.union(a, b);
            }
            (Typ::Unknown(a, _), _) => {
                self.infer.union_value(a, InferTy::Known(b));
            }
            (_, Typ::Unknown(b, _)) => {
                self.infer.union_value(b, InferTy::Known(a));
            }
            _ => {}
        }
    }

    pub fn instantiate(&mut self, typ: TypId) -> TypId {
        let Some(type_params) = self.get_type_params(typ) else {
            return typ;
        };

        let mut subst = FxHashMap::default();
        for t in type_params.iter() {
            subst.insert(*t, self.fresh_var());
        }
        self.substitute(typ, &subst)
    }

    pub fn substitute(&mut self, typ: TypId, subst: &FxHashMap<TypId, TypId>) -> TypId {
        match self.shallow_resolve(typ).clone() {
            Typ::Fn(t) => {
                let type_params = t
                    .type_params
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                let params = t
                    .params
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                let ret = self.substitute(t.ret, subst);
                self.function(type_params, params, ret)
            }
            Typ::Named(t) => {
                let type_params = t
                    .type_params
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                self.named(t.name, type_params)
            }
            Typ::Tuple(fields) => {
                let fields = fields.iter().map(|t| self.substitute(*t, subst)).collect();
                self.tuple(fields)
            }
            Typ::Array(t) => {
                let t = self.substitute(t, subst);
                self.array(t)
            }
            Typ::TypeParam(_) => subst.get(&typ).copied().unwrap_or(typ),
            _ => typ,
        }
    }

    pub fn normalize(&mut self, typ: TypId) -> TypId {
        match self.shallow_resolve(typ).clone() {
            Typ::Named(t) => {
                let type_params = t.type_params.iter().map(|t| self.normalize(*t)).collect();
                self.named(t.name, type_params)
            }
            Typ::Fn(f) => {
                let type_params = f.type_params.iter().map(|t| self.normalize(*t)).collect();
                let params = f.params.iter().map(|t| self.normalize(*t)).collect();
                let ret = self.normalize(f.ret);
                self.function(type_params, params, ret)
            }
            Typ::Tuple(fields) => {
                let fields = fields.iter().map(|t| self.normalize(*t)).collect();
                self.tuple(fields)
            }
            Typ::Array(t) => {
                let t = self.normalize(t);
                self.array(t)
            }
            Typ::Unknown(..) | Typ::TypeParam(..) => {
                unreachable!("Cannot normalize an unknown type.")
            }
            _ => typ,
        }
    }

    pub fn is_unresolved(&mut self, typ: TypId) -> bool {
        match self.shallow_resolve(typ).clone() {
            Typ::Unknown(..) => true,
            Typ::Unit
            | Typ::Bool
            | Typ::F64
            | Typ::I64
            | Typ::U64
            | Typ::String
            | Typ::Never
            | Typ::TypeParam(..) => false,
            Typ::Fn(t) => {
                self.is_unresolved(t.ret)
                    || t.params.iter().any(|t| self.is_unresolved(*t))
                    || t.type_params.iter().any(|t| self.is_unresolved(*t))
            }
            Typ::Named(t) => t.type_params.iter().any(|t| self.is_unresolved(*t)),
            Typ::Tuple(params) => params.iter().any(|t| self.is_unresolved(*t)),
            Typ::Array(t) => self.is_unresolved(t),
        }
    }

    pub fn debug(&mut self, typ: TypId) -> String {
        let mut buf = String::new();
        self.write_typ(typ, &mut buf);
        buf
    }

    fn can_unify_list(&mut self, expected: Rc<[TypId]>, actual: Rc<[TypId]>) -> bool {
        expected.len() == actual.len()
            && expected
                .iter()
                .zip(actual.iter())
                .all(|(a, b)| self.can_unify(*a, *b))
    }

    fn unify_list(&mut self, expected: Rc<[TypId]>, actual: Rc<[TypId]>) {
        expected
            .iter()
            .zip(actual.iter())
            .for_each(|(a, b)| self.unify(*a, *b));
    }

    fn intern(&mut self, typ: Typ) -> TypId {
        if let Some(&id) = self.interner.get(&typ) {
            return id;
        }

        let id = self.arena.alloc(typ.clone());
        self.interner.insert(typ, id);
        id
    }

    fn resolve_var(&mut self, mut typ: TypId) -> TypId {
        while let Typ::Unknown(var, ..) = self.arena[typ]
            && let InferTy::Known(resolved_typ) = self.infer.probe_value(var)
        {
            typ = resolved_typ;
        }
        typ
    }

    fn write_typ(&mut self, typ: TypId, buf: &mut String) {
        use std::fmt::Write;

        match self.shallow_resolve(typ).clone() {
            Typ::Named(t) => {
                write!(buf, "Named({:?})", t.name).unwrap();
                if !t.type_params.is_empty() {
                    buf.push_str("<");
                    let mut sep = "";
                    for p in t.type_params.iter() {
                        buf.push_str(sep);
                        self.write_typ(*p, buf);
                        sep = ", ";
                    }
                    buf.push_str(">");
                }
            }
            Typ::TypeParam(symbol) => {
                write!(buf, "TypeParam({symbol:?})").unwrap();
            }
            Typ::Fn(f) => {
                buf.push_str("fn");
                if !f.type_params.is_empty() {
                    buf.push_str("<");
                    let mut sep = "";
                    for p in f.type_params.iter() {
                        buf.push_str(sep);
                        self.write_typ(*p, buf);
                        sep = ", ";
                    }
                    buf.push_str(">");
                }
                buf.push_str("(");
                let mut sep = "";
                for p in f.params.iter() {
                    buf.push_str(sep);
                    self.write_typ(*p, buf);
                    sep = ", ";
                }
                buf.push_str(") -> ");
                self.write_typ(f.ret, buf);
            }
            Typ::Unit => buf.push_str("()"),
            Typ::Bool => buf.push_str("bool"),
            Typ::F64 => buf.push_str("f64"),
            Typ::I64 => buf.push_str("i64"),
            Typ::U64 => buf.push_str("u64"),
            Typ::String => buf.push_str("string"),
            Typ::Unknown(_, InferConstaint::Int) => buf.push_str("UnknownInt"),
            Typ::Unknown(_, InferConstaint::Any) => buf.push_str("Unknown"),
            Typ::Never => buf.push_str("never"),
            Typ::Tuple(types) => {
                buf.push_str("(");
                let mut sep = "";
                for t in types.iter() {
                    buf.push_str(sep);
                    self.write_typ(*t, buf);
                    sep = ", ";
                }
                buf.push_str(")")
            }
            Typ::Array(element) => {
                buf.push_str("[");
                self.write_typ(element, buf);
                buf.push_str("]");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferTy {
    Known(TypId),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InferConstaint {
    Any,
    Int,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InferId(u32);

impl UnifyKey for InferId {
    type Value = InferTy;
    fn index(&self) -> u32 {
        self.0
    }
    fn from_index(u: u32) -> Self {
        Self(u)
    }
    fn tag() -> &'static str {
        "TyVar"
    }
}

impl UnifyValue for InferTy {
    type Error = NoError;

    fn unify_values(value1: &Self, value2: &Self) -> Result<Self, Self::Error> {
        match (*value1, *value2) {
            (Self::Unknown, Self::Unknown) => Ok(Self::Unknown),
            (Self::Unknown, Self::Known(t)) | (Self::Known(t), Self::Unknown) => Ok(Self::Known(t)),
            (Self::Known(t1), Self::Known(t2)) => {
                debug_assert_eq!(t1, t2);
                Ok(Self::Known(t1))
            }
        }
    }
}
