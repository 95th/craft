use rustc_hash::FxHashMap;

use crate::{
    typechecker::TyCtxt,
    types::{Typ, TypId},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Layout {
    Zst,
    Scalar,
    Struct(Vec<Layout>),
    Array(Box<Layout>),
    Ref(Box<Layout>),
}

pub struct LayoutCtxt<'a> {
    pub subst: &'a FxHashMap<TypId, TypId>,
    pub tcx: &'a mut TyCtxt,
}

pub struct Layouts {
    type_map: FxHashMap<TypId, Layout>,
}

impl Layout {
    pub fn is_zst(&self) -> bool {
        match self {
            Layout::Zst => true,
            Layout::Scalar | Layout::Ref(..) => false,
            Layout::Struct(fields) => fields.iter().all(|x| x.is_zst()),
            Layout::Array(item) => item.is_zst(),
        }
    }
}

impl Layouts {
    pub fn new() -> Self {
        Self {
            type_map: FxHashMap::default(),
        }
    }

    pub fn layout(&mut self, typ: TypId, cx: &mut LayoutCtxt) -> Layout {
        let typ = cx.tcx.types.resolve(typ);
        if let Some(layout) = self.type_map.get(&typ) {
            return layout.clone();
        }

        let layout = self.compute_layout(typ, cx);
        self.type_map.insert(typ, layout.clone());
        layout
    }

    fn compute_layout(&mut self, typ: TypId, cx: &mut LayoutCtxt) -> Layout {
        match *cx.tcx.types.get(typ) {
            Typ::Never | Typ::Unit => Layout::Zst,
            Typ::Bool | Typ::F64 | Typ::I64 | Typ::U64 | Typ::Fn(..) => Layout::Scalar,
            Typ::String => Layout::Struct(vec![Layout::Scalar; 2]),
            Typ::NamedStruct(ref t) => self.struct_layout(cx, t.fields.values().copied().collect()),
            Typ::NamedTuple(ref t) => self.struct_layout(cx, t.fields.iter().copied().collect()),
            Typ::Tuple(ref fields) => self.struct_layout(cx, fields.iter().copied().collect()),
            Typ::Array(element, ..) => {
                let item = self.layout(element, cx);
                Layout::Array(Box::new(item))
            }
            Typ::Ref(t) => {
                let item = self.layout(t, cx);
                Layout::Ref(Box::new(item))
            }
            Typ::Closure(..) => {
                // let mut fields = vec![];
                // if let Some(captures) = cx.tcx.types.closure_captures(expr) {
                //     for symbol in captures.iter() {
                //         let mut typ = cx.tcx.symbol_types[symbol];
                //         if !cx.subst.is_empty() {
                //             typ = cx.tcx.types.substitute(typ, cx.subst);
                //         }
                //         let typ = cx.tcx.types.reference(typ);
                //         fields.push(typ);
                //     }
                // }
                // let env_layout = self.compute_struct_layout(cx, fields);
                // let env_layout = self.intern(env_layout);
                // self.build_struct_layout(vec![addr_layout, env_layout])
                todo!()
            }
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn struct_layout(&mut self, cx: &mut LayoutCtxt, fields: Vec<TypId>) -> Layout {
        let fields: Vec<_> = fields.into_iter().map(|t| self.layout(t, cx)).collect();
        Layout::Struct(fields)
    }
}

#[cfg(test)]
mod tests {
    use crate::{FxIndexMap, bind::SymbolId, interner::StrId};

    use super::*;

    fn assert_layout(typ: Typ, expected_layout: Layout) {
        let mut layouts = Layouts::new();
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };

        let typ = cx.tcx.types.intern(typ);
        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_simple() {
        assert_layout(Typ::Unit, Layout::Zst);
        assert_layout(Typ::Unit, Layout::Zst);
        assert_layout(Typ::Bool, Layout::Scalar);
        assert_layout(Typ::I64, Layout::Scalar);
        assert_layout(Typ::U64, Layout::Scalar);
        assert_layout(Typ::F64, Layout::Scalar);
        assert_layout(
            Typ::String,
            Layout::Struct(vec![Layout::Scalar, Layout::Scalar]),
        );
    }

    #[test]
    fn test_array() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = cx.tcx.types.array(cx.tcx.types.u64, 10);

        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, Layout::Array(Box::new(Layout::Scalar)));
    }

    #[test]
    fn test_array_of_zst() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = cx.tcx.types.array(cx.tcx.types.unit, 10);

        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, Layout::Array(Box::new(Layout::Zst)));
        assert!(layout.is_zst());
    }

    #[test]
    fn test_fn() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = cx.tcx.types.function(
            [].into(),
            [cx.tcx.types.bool, cx.tcx.types.u64].into(),
            cx.tcx.types.bool,
        );

        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, Layout::Scalar);
    }

    #[test]
    fn test_struct() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), cx.tcx.types.bool);
            fields.insert(StrId::from_idx(1), cx.tcx.types.u64);
            cx.tcx.types.named_struct(name, [].into(), fields)
        };

        let layout = layouts.layout(typ, cx);
        let expected_layout = Layout::Struct(vec![Layout::Scalar, Layout::Scalar]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_nested_struct() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let inner_typ = {
            let name = SymbolId::from_idx(0);
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), cx.tcx.types.bool);
            fields.insert(StrId::from_idx(1), cx.tcx.types.u64);
            cx.tcx.types.named_struct(name, [].into(), fields)
        };
        let typ = {
            let name = SymbolId::from_idx(1);
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), cx.tcx.types.bool);
            fields.insert(StrId::from_idx(1), inner_typ);
            cx.tcx.types.named_struct(name, [].into(), fields)
        };

        let layout = layouts.layout(typ, cx);
        let expected_layout = Layout::Struct(vec![
            Layout::Scalar,
            Layout::Struct(vec![Layout::Scalar, Layout::Scalar]),
        ]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_empty_struct() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            cx.tcx
                .types
                .named_struct(name, [].into(), FxIndexMap::default())
        };

        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, Layout::Struct(vec![]));
        assert!(layout.is_zst());
    }

    #[test]
    fn test_struct_containing_zst_fields() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), cx.tcx.types.unit);
            fields.insert(StrId::from_idx(1), cx.tcx.types.unit);
            cx.tcx.types.named_struct(name, [].into(), fields)
        };

        let layout = layouts.layout(typ, cx);
        assert_eq!(layout, Layout::Struct(vec![Layout::Zst, Layout::Zst]));
        assert!(layout.is_zst());
    }

    #[test]
    fn test_tuple() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            cx.tcx.types.named_tuple(
                name,
                [].into(),
                [cx.tcx.types.bool, cx.tcx.types.unit, cx.tcx.types.u64].into(),
            )
        };

        let layout = layouts.layout(typ, cx);
        let expected_layout = Layout::Struct(vec![Layout::Scalar, Layout::Zst, Layout::Scalar]);
        assert_eq!(layout, expected_layout);
    }
}
