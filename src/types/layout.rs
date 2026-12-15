use rustc_hash::FxHashMap;

use crate::{
    arena::{Arena, Id},
    typechecker::TyCtxt,
    types::{Typ, TypId},
};

pub type LayoutId = Id<Layout>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Layout {
    pub size: u32,
    pub align: u32,
    pub kind: LayoutKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LayoutKind {
    Scalar,
    Struct { fields: Vec<FieldLayout> },
    Array(LayoutId),
    Heap(LayoutId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldLayout {
    pub offset: u32,
    pub layout: LayoutId,
}

pub struct LayoutCtxt<'a> {
    pub subst: &'a FxHashMap<TypId, TypId>,
    pub tcx: &'a mut TyCtxt,
}

pub struct Layouts {
    arena: Arena<Layout>,
    map: FxHashMap<Layout, LayoutId>,
    type_map: FxHashMap<TypId, LayoutId>,
}

impl Layouts {
    pub fn new() -> Self {
        Self {
            arena: Arena::new(),
            map: FxHashMap::default(),
            type_map: FxHashMap::default(),
        }
    }

    pub fn get(&self, layout: LayoutId) -> &Layout {
        &self.arena[layout]
    }

    pub fn layout(&mut self, typ: TypId, cx: &mut LayoutCtxt) -> LayoutId {
        let typ = cx.tcx.types.resolve(typ);
        if let Some(&layout) = self.type_map.get(&typ) {
            return layout;
        }

        let layout = self.compute_layout(typ, cx);
        let id = self.intern(layout);
        self.type_map.insert(typ, id);
        id
    }

    pub fn heap_cell(&mut self, layout: LayoutId) -> LayoutId {
        self.intern(Layout {
            size: 8,
            align: 8,
            kind: LayoutKind::Heap(layout),
        })
    }

    pub fn u8(&mut self) -> LayoutId {
        self.intern(Layout {
            size: 1,
            align: 1,
            kind: LayoutKind::Scalar,
        })
    }

    pub fn array(&mut self, item: LayoutId, len: usize) -> LayoutId {
        let layout = &self.arena[item];
        self.intern(Layout {
            size: layout.size * len as u32,
            align: layout.align,
            kind: LayoutKind::Array(item),
        })
    }

    fn intern(&mut self, layout: Layout) -> LayoutId {
        if let Some(&layout) = self.map.get(&layout) {
            return layout;
        }

        let id = self.arena.alloc(layout.clone());
        self.map.insert(layout, id);
        id
    }

    fn compute_layout(&mut self, typ: TypId, cx: &mut LayoutCtxt) -> Layout {
        match *cx.tcx.types.get(typ) {
            Typ::Never | Typ::Unit => Layout {
                size: 0,
                align: 1,
                kind: LayoutKind::Scalar,
            },
            Typ::Bool => Layout {
                size: 1,
                align: 1,
                kind: LayoutKind::Scalar,
            },
            Typ::F64 | Typ::I64 | Typ::U64 | Typ::Fn(..) => Layout {
                size: 8,
                align: 8,
                kind: LayoutKind::Scalar,
            },
            Typ::String => Layout {
                size: 8,
                align: 8,
                kind: LayoutKind::Scalar,
            },
            Typ::NamedStruct(ref t) => {
                self.compute_struct_layout(cx, t.fields.values().copied().collect())
            }
            Typ::NamedTuple(ref t) => {
                self.compute_struct_layout(cx, t.fields.iter().copied().collect())
            }
            Typ::Tuple(ref fields) => {
                self.compute_struct_layout(cx, fields.iter().copied().collect())
            }
            Typ::Array(element, len) => {
                let item = self.layout(element, cx);
                let item_layout = &self.arena[item];
                Layout {
                    size: item_layout.size * len,
                    align: item_layout.align,
                    kind: LayoutKind::Array(item),
                }
            }
            Typ::Ref(t) => {
                let item = self.layout(t, cx);
                Layout {
                    size: 8,
                    align: 8,
                    kind: LayoutKind::Heap(item),
                }
            }
            Typ::Closure(expr, ..) => {
                let mut fields = vec![];
                if let Some(captures) = cx.tcx.types.closure_captures(expr) {
                    for symbol in captures.iter() {
                        let mut typ = cx.tcx.symbol_types[symbol];
                        if !cx.subst.is_empty() {
                            typ = cx.tcx.types.substitute(typ, cx.subst);
                        }
                        let typ = cx.tcx.types.reference(typ);
                        fields.push(typ);
                    }
                }
                let addr_layout = self.intern(Layout {
                    size: 8,
                    align: 8,
                    kind: LayoutKind::Scalar,
                });
                let env_layout = self.compute_struct_layout(cx, fields);
                let env_layout = self.intern(env_layout);
                self.build_struct_layout(vec![addr_layout, env_layout])
            }
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn compute_struct_layout(&mut self, cx: &mut LayoutCtxt, fields: Vec<TypId>) -> Layout {
        let layouts = fields.into_iter().map(|t| self.layout(t, cx)).collect();
        self.build_struct_layout(layouts)
    }

    fn build_struct_layout(&self, layouts: Vec<LayoutId>) -> Layout {
        let align = layouts
            .iter()
            .map(|x| self.arena[*x].align)
            .max()
            .unwrap_or(1);

        let mut fields = Vec::new();
        let mut offset = 0;
        for layout in layouts {
            let size = self.arena[layout].size;
            fields.push(FieldLayout { offset, layout });
            offset += size;
            offset = offset.next_multiple_of(align);
        }
        Layout {
            size: offset,
            align,
            kind: LayoutKind::Struct { fields },
        }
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
        assert_eq!(layouts.arena[layout], expected_layout);
    }

    #[test]
    fn test_bool() {
        assert_layout(
            Typ::Bool,
            Layout {
                size: 1,
                align: 1,
                kind: LayoutKind::Scalar,
            },
        )
    }

    #[test]
    fn test_unit() {
        assert_layout(
            Typ::Unit,
            Layout {
                size: 0,
                align: 1,
                kind: LayoutKind::Scalar,
            },
        )
    }

    #[test]
    fn test_u64() {
        assert_layout(
            Typ::U64,
            Layout {
                size: 8,
                align: 8,
                kind: LayoutKind::Scalar,
            },
        )
    }

    #[test]
    fn test_string() {
        assert_layout(
            Typ::String,
            Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Scalar,
            },
        )
    }

    #[test]
    fn test_array() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = cx.tcx.types.array(cx.tcx.types.u64, 10);

        let u64_layout = layouts.layout(cx.tcx.types.u64, cx);
        let layout = layouts.layout(typ, cx);
        let expected_layout = layouts.intern(Layout {
            size: 80,
            align: 8,
            kind: LayoutKind::Array(u64_layout),
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_array_of_zst() {
        let cx = &mut LayoutCtxt {
            subst: &Default::default(),
            tcx: &mut TyCtxt::default(),
        };
        let mut layouts = Layouts::new();
        let typ = cx.tcx.types.array(cx.tcx.types.unit, 10);

        let unit_layout = layouts.layout(cx.tcx.types.unit, cx);
        let layout = layouts.layout(typ, cx);
        let expected_layout = layouts.intern(Layout {
            size: 0,
            align: 1,
            kind: LayoutKind::Array(unit_layout),
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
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
        let expected_layout = layouts.intern(Layout {
            size: 8,
            align: 8,
            kind: LayoutKind::Scalar,
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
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
        let expected_layout = {
            let layout_bool = layouts.layout(cx.tcx.types.bool, cx);
            let layout_u64 = layouts.layout(cx.tcx.types.u64, cx);
            layouts.intern(Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Struct {
                    fields: vec![
                        FieldLayout {
                            offset: 0,
                            layout: layout_bool,
                        },
                        FieldLayout {
                            offset: 8,
                            layout: layout_u64,
                        },
                    ],
                },
            })
        };
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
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
        let expected_layout = {
            let layout_bool = layouts.layout(cx.tcx.types.bool, cx);
            let layout_u64 = layouts.layout(cx.tcx.types.u64, cx);
            let layout_struct = layouts.intern(Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Struct {
                    fields: vec![
                        FieldLayout {
                            offset: 0,
                            layout: layout_bool,
                        },
                        FieldLayout {
                            offset: 8,
                            layout: layout_u64,
                        },
                    ],
                },
            });
            layouts.intern(Layout {
                size: 24,
                align: 8,
                kind: LayoutKind::Struct {
                    fields: vec![
                        FieldLayout {
                            offset: 0,
                            layout: layout_bool,
                        },
                        FieldLayout {
                            offset: 8,
                            layout: layout_struct,
                        },
                    ],
                },
            })
        };
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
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
        let expected_layout = layouts.intern(Layout {
            size: 0,
            align: 1,
            kind: LayoutKind::Struct { fields: vec![] },
        });

        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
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
        let expected_layout = {
            let field_layout = layouts.layout(cx.tcx.types.unit, cx);
            layouts.intern(Layout {
                size: 0,
                align: 1,
                kind: LayoutKind::Struct {
                    fields: vec![
                        FieldLayout {
                            offset: 0,
                            layout: field_layout,
                        },
                        FieldLayout {
                            offset: 0,
                            layout: field_layout,
                        },
                    ],
                },
            })
        };
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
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
                [cx.tcx.types.bool, cx.tcx.types.u64].into(),
            )
        };

        let layout = layouts.layout(typ, cx);
        let expected_layout = {
            let layout_bool = layouts.layout(cx.tcx.types.bool, cx);
            let layout_u64 = layouts.layout(cx.tcx.types.u64, cx);
            layouts.intern(Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Struct {
                    fields: vec![
                        FieldLayout {
                            offset: 0,
                            layout: layout_bool,
                        },
                        FieldLayout {
                            offset: 8,
                            layout: layout_u64,
                        },
                    ],
                },
            })
        };
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
    }
}
