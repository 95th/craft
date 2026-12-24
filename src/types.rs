use std::hash::Hash;

use ena::unify::{InPlaceUnificationTable, NoError, UnifyKey, UnifyValue};
use rustc_hash::FxHashMap;

use crate::{
    FxIndexMap, P,
    arena::{Arena, Id},
    ast::ExprId,
    bind::SymbolId,
    interner::StrId,
};

pub type TypId = Id<Typ>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Typ {
    Never,
    Unknown(InferId, InferConstraint),
    Unit,
    Bool,
    F64,
    I64,
    U64,
    String,
    Ref(TypId),
    NamedStruct(NamedStructTy),
    NamedTuple(NamedTupleTy),
    TypeParam(SymbolId),
    Fn(FnTy),
    Closure(ClosureTy),
    Tuple(P<[TypId]>),
    Array(TypId, u32),
    DynArray(TypId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FnTy {
    pub type_params: P<[TypId]>,
    pub params: P<[TypId]>,
    pub ret: TypId,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClosureTy {
    pub sig: FnTy,
    pub decl: ExprId,
    pub captures: P<[(SymbolId, TypId)]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedStructTy {
    pub name: SymbolId,
    pub type_params: P<[TypId]>,
    pub fields: P<FxIndexMap<StrId, TypId>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedTupleTy {
    pub name: SymbolId,
    pub type_params: P<[TypId]>,
    pub fields: P<[TypId]>,
}

impl Hash for NamedStructTy {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.type_params.hash(state);
    }
}

impl Hash for NamedTupleTy {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.type_params.hash(state);
    }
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

impl Default for TypeContext {
    fn default() -> Self {
        Self::new()
    }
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

    pub fn tuple(&mut self, fields: P<[TypId]>) -> TypId {
        self.intern(Typ::Tuple(fields))
    }

    pub fn array(&mut self, element: TypId, len: u32) -> TypId {
        self.intern(Typ::Array(element, len))
    }

    pub fn dyn_array(&mut self, element: TypId) -> TypId {
        self.intern(Typ::DynArray(element))
    }

    pub fn function(&mut self, type_params: P<[TypId]>, params: P<[TypId]>, ret: TypId) -> TypId {
        self.intern(Typ::Fn(FnTy {
            type_params,
            params,
            ret,
        }))
    }

    pub fn closure(
        &mut self,
        expr: ExprId,
        params: P<[TypId]>,
        ret: TypId,
        captures: P<[(SymbolId, TypId)]>,
    ) -> TypId {
        self.intern(Typ::Closure(ClosureTy {
            sig: FnTy {
                type_params: [].into(),
                params,
                ret,
            },
            decl: expr,
            captures,
        }))
    }

    pub fn reference(&mut self, typ: TypId) -> TypId {
        self.intern(Typ::Ref(typ))
    }

    pub fn named_struct(
        &mut self,
        name: SymbolId,
        type_params: P<[TypId]>,
        fields: FxIndexMap<StrId, TypId>,
    ) -> TypId {
        self.intern(Typ::NamedStruct(NamedStructTy {
            name,
            type_params,
            fields: P::new(fields),
        }))
    }

    pub fn named_tuple(
        &mut self,
        name: SymbolId,
        type_params: P<[TypId]>,
        fields: P<[TypId]>,
    ) -> TypId {
        self.intern(Typ::NamedTuple(NamedTupleTy {
            name,
            type_params,
            fields,
        }))
    }

    pub fn type_param(&mut self, name: SymbolId) -> TypId {
        self.intern(Typ::TypeParam(name))
    }

    pub fn fresh_var(&mut self) -> TypId {
        let var = self.infer.new_key(InferTy::Unknown);
        self.arena.alloc(Typ::Unknown(var, InferConstraint::Any))
    }

    pub fn fresh_int_var(&mut self) -> TypId {
        let var = self.infer.new_key(InferTy::Unknown);
        self.arena.alloc(Typ::Unknown(var, InferConstraint::Int))
    }

    pub fn get(&self, typ: TypId) -> &Typ {
        &self.arena[typ]
    }

    pub fn get_type_params(&mut self, typ: TypId) -> Option<P<[TypId]>> {
        match self.shallow_resolve(typ) {
            Typ::Fn(t) if !t.type_params.is_empty() => Some(t.type_params.clone()),
            Typ::NamedStruct(t) if !t.type_params.is_empty() => Some(t.type_params.clone()),
            Typ::NamedTuple(t) if !t.type_params.is_empty() => Some(t.type_params.clone()),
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
            (Typ::Tuple(a), Typ::Tuple(b)) => self.can_unify_list(&a, &b),
            (Typ::Fn(a), Typ::Fn(b)) => {
                self.can_unify_list(&a.params, &b.params) && self.can_unify(a.ret, b.ret)
            }
            (Typ::Closure(a, ..), Typ::Closure(b, ..)) => a == b,
            (Typ::NamedStruct(a), Typ::NamedStruct(b)) => {
                a.name == b.name && self.can_unify_list(&a.type_params, &b.type_params)
            }
            (Typ::NamedTuple(a), Typ::NamedTuple(b)) => {
                a.name == b.name && self.can_unify_list(&a.type_params, &b.type_params)
            }
            (Typ::Array(a, len_a), Typ::Array(b, len_b)) => len_a == len_b && self.can_unify(a, b),
            (Typ::DynArray(a), Typ::DynArray(b)) => self.can_unify(a, b),
            (Typ::Ref(a), Typ::Ref(b)) => self.can_unify(a, b),
            (Typ::Unknown(..), Typ::Unknown(..)) => true,
            (Typ::Unknown(_, constraint), known) | (known, Typ::Unknown(_, constraint)) => {
                match constraint {
                    InferConstraint::Any => true,
                    InferConstraint::Int => matches!(known, Typ::I64 | Typ::U64),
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
            (Typ::Tuple(a), Typ::Tuple(b)) => self.unify_list(&a, &b),
            (Typ::Fn(a), Typ::Fn(b)) => {
                self.unify_list(&a.type_params, &b.type_params);
                self.unify_list(&a.params, &b.params);
                self.unify(a.ret, b.ret)
            }
            (Typ::Closure(a), Typ::Closure(b)) => {
                self.unify_list(&a.sig.type_params, &b.sig.type_params);
                self.unify_list(&a.sig.params, &b.sig.params);
                self.unify(a.sig.ret, b.sig.ret)
            }
            (Typ::NamedStruct(a), Typ::NamedStruct(b)) => {
                self.unify_list(&a.type_params, &b.type_params);
                for (a, b) in a.fields.values().zip(b.fields.values()) {
                    self.unify(*a, *b);
                }
            }
            (Typ::Array(a, ..), Typ::Array(b, ..))
            | (Typ::DynArray(a), Typ::DynArray(b))
            | (Typ::Ref(a), Typ::Ref(b)) => self.unify(a, b),
            (Typ::Unknown(a, InferConstraint::Any), Typ::Unknown(b, InferConstraint::Any))
            | (Typ::Unknown(a, InferConstraint::Int), Typ::Unknown(b, InferConstraint::Int)) => {
                self.infer.union(a, b);
            }
            (Typ::Unknown(a, InferConstraint::Any), _) => {
                self.infer.union_value(a, InferTy::Known(b));
            }
            (_, Typ::Unknown(b, InferConstraint::Any)) => {
                self.infer.union_value(b, InferTy::Known(a));
            }
            (Typ::Unknown(a, InferConstraint::Int), _) => {
                self.infer.union_value(a, InferTy::Known(b));
            }
            (_, Typ::Unknown(b, InferConstraint::Int)) => {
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
        if let Some(&subst_typ) = subst.get(&typ) {
            return subst_typ;
        }
        match self.get(typ).clone() {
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
            Typ::NamedStruct(t) => {
                let type_params = t
                    .type_params
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                let fields = t
                    .fields
                    .iter()
                    .map(|(name, t)| (*name, self.substitute(*t, subst)))
                    .collect();
                self.named_struct(t.name, type_params, fields)
            }
            Typ::NamedTuple(t) => {
                let type_params = t
                    .type_params
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                let fields = t
                    .fields
                    .iter()
                    .map(|t| self.substitute(*t, subst))
                    .collect();
                self.named_tuple(t.name, type_params, fields)
            }
            Typ::Tuple(fields) => {
                let fields = fields.iter().map(|t| self.substitute(*t, subst)).collect();
                self.tuple(fields)
            }
            Typ::Array(t, len) => {
                let t = self.substitute(t, subst);
                self.array(t, len)
            }
            Typ::DynArray(t) => {
                let t = self.substitute(t, subst);
                self.dyn_array(t)
            }
            Typ::Ref(t) => {
                let t = self.substitute(t, subst);
                self.reference(t)
            }
            Typ::Unknown(var, ..) => match self.infer.probe_value(var) {
                InferTy::Known(typ) => self.substitute(typ, subst),
                InferTy::Unknown => typ,
            },
            _ => typ,
        }
    }

    pub fn resolve(&mut self, typ: TypId) -> TypId {
        match self.shallow_resolve(typ).clone() {
            Typ::NamedStruct(t) => {
                let type_params = t.type_params.iter().map(|t| self.resolve(*t)).collect();
                let fields = t
                    .fields
                    .iter()
                    .map(|(name, t)| (*name, self.resolve(*t)))
                    .collect();
                self.named_struct(t.name, type_params, fields)
            }
            Typ::NamedTuple(t) => {
                let type_params = t.type_params.iter().map(|t| self.resolve(*t)).collect();
                let fields = t.fields.iter().map(|t| self.resolve(*t)).collect();
                self.named_tuple(t.name, type_params, fields)
            }
            Typ::Fn(f) => {
                let type_params = f.type_params.iter().map(|t| self.resolve(*t)).collect();
                let params = f.params.iter().map(|t| self.resolve(*t)).collect();
                let ret = self.resolve(f.ret);
                self.function(type_params, params, ret)
            }
            Typ::Tuple(fields) => {
                let fields = fields.iter().map(|t| self.resolve(*t)).collect();
                self.tuple(fields)
            }
            Typ::Array(t, len) => {
                let t = self.resolve(t);
                self.array(t, len)
            }
            Typ::DynArray(t) => {
                let t = self.resolve(t);
                self.dyn_array(t)
            }
            Typ::Ref(t) => {
                let t = self.resolve(t);
                self.reference(t)
            }
            Typ::Unknown(..) | Typ::TypeParam(..) => {
                unreachable!("Cannot resolve an unknown type.")
            }
            t => self.intern(t),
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
            | Typ::TypeParam(..)
            | Typ::Closure(..) => false,
            Typ::Fn(t) => {
                self.is_unresolved(t.ret)
                    || t.params.iter().any(|t| self.is_unresolved(*t))
                    || t.type_params.iter().any(|t| self.is_unresolved(*t))
            }
            Typ::NamedStruct(t) => {
                t.type_params.iter().any(|t| self.is_unresolved(*t))
                    || t.fields.values().any(|t| self.is_unresolved(*t))
            }
            Typ::NamedTuple(t) => {
                t.type_params.iter().any(|t| self.is_unresolved(*t))
                    || t.fields.iter().any(|t| self.is_unresolved(*t))
            }
            Typ::Tuple(params) => params.iter().any(|t| self.is_unresolved(*t)),
            Typ::Array(t, ..) | Typ::DynArray(t) | Typ::Ref(t) => self.is_unresolved(t),
        }
    }

    pub fn debug(&mut self, typ: TypId) -> String {
        let mut buf = String::new();
        self.write_typ(typ, &mut buf);
        buf
    }

    fn can_unify_list(&mut self, expected: &[TypId], actual: &[TypId]) -> bool {
        expected.len() == actual.len()
            && expected
                .iter()
                .zip(actual.iter())
                .all(|(a, b)| self.can_unify(*a, *b))
    }

    fn unify_list(&mut self, expected: &[TypId], actual: &[TypId]) {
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
            Typ::NamedStruct(t) => {
                write!(buf, "Named({:?})", t.name).unwrap();
                if !t.type_params.is_empty() {
                    buf.push('<');
                    let mut sep = "";
                    for p in t.type_params.iter() {
                        buf.push_str(sep);
                        self.write_typ(*p, buf);
                        sep = ", ";
                    }
                    buf.push('>');
                }
            }
            Typ::NamedTuple(t) => {
                write!(buf, "Named({:?})", t.name).unwrap();
                if !t.type_params.is_empty() {
                    buf.push('<');
                    let mut sep = "";
                    for p in t.type_params.iter() {
                        buf.push_str(sep);
                        self.write_typ(*p, buf);
                        sep = ", ";
                    }
                    buf.push('>');
                }
            }
            Typ::TypeParam(symbol) => {
                write!(buf, "TypeParam({symbol:?})").unwrap();
            }
            Typ::Fn(f) => {
                buf.push_str("fn");
                if !f.type_params.is_empty() {
                    buf.push('<');
                    let mut sep = "";
                    for p in f.type_params.iter() {
                        buf.push_str(sep);
                        self.write_typ(*p, buf);
                        sep = ", ";
                    }
                    buf.push('>');
                }
                buf.push('(');
                let mut sep = "";
                for p in f.params.iter() {
                    buf.push_str(sep);
                    self.write_typ(*p, buf);
                    sep = ", ";
                }
                buf.push_str(") -> ");
                self.write_typ(f.ret, buf);
            }
            Typ::Closure(f) => {
                write!(buf, "closure:{}", f.decl.to_idx()).unwrap();
            }
            Typ::Unit => buf.push_str("()"),
            Typ::Bool => buf.push_str("bool"),
            Typ::F64 => buf.push_str("f64"),
            Typ::I64 => buf.push_str("i64"),
            Typ::U64 => buf.push_str("u64"),
            Typ::String => buf.push_str("string"),
            Typ::Unknown(_, InferConstraint::Int) => buf.push_str("UnknownInt"),
            Typ::Unknown(_, InferConstraint::Any) => buf.push_str("Unknown"),
            Typ::Never => buf.push_str("never"),
            Typ::Tuple(types) => {
                buf.push('(');
                let mut sep = "";
                for t in types.iter() {
                    buf.push_str(sep);
                    self.write_typ(*t, buf);
                    sep = ", ";
                }
                buf.push(')')
            }
            Typ::Array(element, len) => {
                buf.push('[');
                self.write_typ(element, buf);
                write!(buf, "; {len}").unwrap();
                buf.push(']');
            }
            Typ::DynArray(element) => {
                buf.push('[');
                self.write_typ(element, buf);
                buf.push(']');
            }
            Typ::Ref(e) => {
                buf.push('&');
                self.write_typ(e, buf);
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
pub enum InferConstraint {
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

#[cfg(test)]
mod tests {
    use crate::types::TypeContext;

    #[test]
    fn test_resolve_simple() {
        let mut ctx = TypeContext::new();
        let t = ctx.fresh_var();
        ctx.unify(t, ctx.f64);
        assert_eq!(ctx.resolve(t), ctx.f64);
        assert_eq!(ctx.resolve(t), ctx.f64);
    }

    #[test]
    fn test_resolve_function() {
        let mut ctx = TypeContext::new();
        let t = ctx.fresh_var();
        let f = ctx.function([].into(), [t].into(), t);
        let resolved = ctx.function([].into(), [ctx.f64].into(), ctx.f64);
        ctx.unify(t, ctx.f64);
        assert_eq!(ctx.resolve(f), resolved);
        assert_eq!(ctx.resolve(f), resolved);
    }
}
