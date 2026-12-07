use std::fmt;

use rustc_hash::FxHashMap;

use crate::{
    arena::{Arena, Id},
    types::{Typ, TypId, TypeContext},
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
    Empty,
    Scaler,
    Struct { fields: Vec<FieldLayout> },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldLayout {
    pub offset: u32,
    pub layout: LayoutId,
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

    pub fn layout(&mut self, typ: TypId, ctx: &TypeContext) -> LayoutId {
        if let Some(&layout) = self.type_map.get(&typ) {
            return layout;
        }

        let layout = self.compute_layout(typ, ctx);
        let id = self.intern(layout);
        self.type_map.insert(typ, id);
        id
    }

    pub fn debug(&self, layout: LayoutId) -> impl fmt::Debug {
        LayoutDebug(layout, self)
    }

    fn intern(&mut self, layout: Layout) -> LayoutId {
        if let Some(&layout) = self.map.get(&layout) {
            return layout;
        }

        let id = self.arena.alloc(layout.clone());
        self.map.insert(layout, id);
        id
    }

    fn compute_layout(&mut self, typ: TypId, ctx: &TypeContext) -> Layout {
        match ctx.get(typ) {
            Typ::Never | Typ::Unit => Layout {
                size: 0,
                align: 1,
                kind: LayoutKind::Empty,
            },
            Typ::Bool => Layout {
                size: 1,
                align: 1,
                kind: LayoutKind::Scaler,
            },
            Typ::F64 | Typ::I64 | Typ::U64 | Typ::Fn(..) => Layout {
                size: 8,
                align: 8,
                kind: LayoutKind::Scaler,
            },
            Typ::String => Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Scaler,
            },
            Typ::Named(t) => {
                if let Some(p) = ctx.structs.get(&t.name) {
                    self.compute_struct_layout(ctx, p.fields.values().copied())
                } else if let Some(p) = ctx.tuples.get(&t.name) {
                    self.compute_struct_layout(ctx, p.fields.iter().copied())
                } else {
                    unreachable!()
                }
            }
            Typ::Tuple(fields) => self.compute_struct_layout(ctx, fields.iter().copied()),
            Typ::Array(_) => Layout {
                size: 16,
                align: 8,
                kind: LayoutKind::Scaler,
            },
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn compute_struct_layout(
        &mut self,
        ctx: &TypeContext,
        fields: impl Iterator<Item = TypId> + ExactSizeIterator,
    ) -> Layout {
        let layouts: Vec<_> = fields.map(|t| self.layout(t, ctx)).collect();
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

struct LayoutDebug<'a>(LayoutId, &'a Layouts);

impl fmt::Debug for LayoutDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(id, layouts) = *self;

        let layout = &layouts.arena[id];
        write!(
            f,
            "Layout {{ size: {}, align: {}, kind: ",
            layout.size, layout.align
        )?;
        match layout.kind {
            LayoutKind::Empty => write!(f, "Empty")?,
            LayoutKind::Scaler => write!(f, "Scaler")?,
            LayoutKind::Struct { ref fields } => {
                write!(f, "Struct [")?;
                let mut sep = "";
                for field in fields {
                    write!(
                        f,
                        "{sep}Field {{ offset: {}, layout: {:?} }}",
                        field.offset,
                        layouts.debug(field.layout)
                    )?;
                    sep = ", ";
                }
                write!(f, "]")?;
            }
        }

        write!(f, "}}")
    }
}

#[cfg(test)]
mod tests {
    use crate::{FxIndexMap, bind::SymbolId, interner::StrId};

    use super::*;

    fn assert_layout(typ: Typ, expected_layout: Layout) {
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();

        let typ = ctx.intern(typ);
        let layout = layouts.layout(typ, &ctx);
        assert_eq!(layouts.arena[layout], expected_layout);
    }

    #[test]
    fn test_bool() {
        assert_layout(
            Typ::Bool,
            Layout {
                size: 1,
                align: 1,
                kind: LayoutKind::Scaler,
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
                kind: LayoutKind::Empty,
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
                kind: LayoutKind::Scaler,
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
                kind: LayoutKind::Scaler,
            },
        )
    }

    #[test]
    fn test_array() {
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = ctx.array(ctx.u64);

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = layouts.intern(Layout {
            size: 16,
            align: 8,
            kind: LayoutKind::Scaler,
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_array_of_zst() {
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = ctx.array(ctx.unit);

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = layouts.intern(Layout {
            size: 16,
            align: 8,
            kind: LayoutKind::Scaler,
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_fn() {
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = ctx.function([].into(), [ctx.bool, ctx.u64].into(), ctx.bool);

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = layouts.intern(Layout {
            size: 8,
            align: 8,
            kind: LayoutKind::Scaler,
        });
        assert_eq!(layouts.arena[layout], layouts.arena[expected_layout]);
        assert_eq!(layout, expected_layout);
    }

    #[test]
    fn test_struct() {
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let typ = ctx.named(name, [].into());
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), ctx.bool);
            fields.insert(StrId::from_idx(1), ctx.u64);
            ctx.add_struct(name, typ, fields);
            typ
        };

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = {
            let layout_bool = layouts.layout(ctx.bool, &ctx);
            let layout_u64 = layouts.layout(ctx.u64, &ctx);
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
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let inner_typ = {
            let name = SymbolId::from_idx(0);
            let typ = ctx.named(name, [].into());
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), ctx.bool);
            fields.insert(StrId::from_idx(1), ctx.u64);
            ctx.add_struct(name, typ, fields);
            typ
        };
        let typ = {
            let name = SymbolId::from_idx(1);
            let typ = ctx.named(name, [].into());
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), ctx.bool);
            fields.insert(StrId::from_idx(1), inner_typ);
            ctx.add_struct(name, typ, fields);
            typ
        };

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = {
            let layout_bool = layouts.layout(ctx.bool, &ctx);
            let layout_u64 = layouts.layout(ctx.u64, &ctx);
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
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let typ = ctx.named(name, [].into());
            let fields = FxIndexMap::default();
            ctx.add_struct(name, typ, fields);
            typ
        };

        let layout = layouts.layout(typ, &ctx);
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
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let typ = ctx.named(name, [].into());
            let mut fields = FxIndexMap::default();
            fields.insert(StrId::from_idx(0), ctx.unit);
            fields.insert(StrId::from_idx(1), ctx.unit);
            ctx.add_struct(name, typ, fields);
            typ
        };

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = {
            let field_layout = layouts.layout(ctx.unit, &ctx);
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
        let mut ctx = TypeContext::new();
        let mut layouts = Layouts::new();
        let typ = {
            let name = SymbolId::from_idx(0);
            let typ = ctx.named(name, [].into());
            ctx.add_tuple_struct(name, typ, [ctx.bool, ctx.u64].into());
            typ
        };

        let layout = layouts.layout(typ, &ctx);
        let expected_layout = {
            let layout_bool = layouts.layout(ctx.bool, &ctx);
            let layout_u64 = layouts.layout(ctx.u64, &ctx);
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
