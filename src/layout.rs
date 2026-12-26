use inkwell::{AddressSpace, targets::TargetData, types::BasicTypeEnum};
use rustc_hash::FxHashMap;

use crate::arena::{Arena, Id};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Layout {
    Scalar,
    Ref,
    Struct {
        fields: Vec<FieldLayout>,
    },
    Array {
        elem: LayoutId,
        stride: u64,
        len: u64,
    },
    DynArray {
        elem: LayoutId,
        stride: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldLayout {
    pub offset: u64,
    pub layout: LayoutId,
}

pub type LayoutId = Id<Layout>;

pub struct Layouts {
    arena: Arena<Layout>,
    map: FxHashMap<Layout, LayoutId>,
}

impl Layouts {
    pub fn new() -> Self {
        Self {
            arena: Arena::new(),
            map: FxHashMap::default(),
        }
    }

    pub fn of(&mut self, typ: BasicTypeEnum, target_data: &TargetData) -> LayoutId {
        match typ {
            BasicTypeEnum::ArrayType(t) => {
                let elem_typ = t.get_element_type();
                let elem = self.of(elem_typ, target_data);
                let stride = target_data.get_abi_size(&elem_typ);
                let len = t.len();
                self.array(elem, stride, len as u64)
            }
            BasicTypeEnum::FloatType(..) | BasicTypeEnum::IntType(..) => self.scalar(),
            BasicTypeEnum::PointerType(t) => {
                if t.get_address_space() == AddressSpace::default() {
                    self.scalar()
                } else {
                    self.reference()
                }
            }
            BasicTypeEnum::StructType(t) => {
                let mut fields = Vec::with_capacity(t.count_fields() as usize);
                for i in 0..t.count_fields() {
                    let offset = target_data.offset_of_element(&t, i).unwrap();
                    let field_typ = t.get_field_type_at_index(i).unwrap();
                    let layout = self.of(field_typ, target_data);
                    fields.push(FieldLayout { offset, layout });
                }
                self.structure(fields)
            }
            _ => unreachable!(),
        }
    }

    pub fn reference(&mut self) -> LayoutId {
        self.intern(Layout::Ref)
    }

    pub fn scalar(&mut self) -> LayoutId {
        self.intern(Layout::Scalar)
    }

    pub fn structure(&mut self, fields: Vec<FieldLayout>) -> LayoutId {
        self.intern(Layout::Struct { fields })
    }

    pub fn array(&mut self, elem: LayoutId, stride: u64, len: u64) -> LayoutId {
        self.intern(Layout::Array { elem, stride, len })
    }

    pub fn dyn_array(&mut self, elem: LayoutId, stride: u64) -> LayoutId {
        self.intern(Layout::DynArray { elem, stride })
    }

    pub fn get(&self, layout: LayoutId) -> &Layout {
        &self.arena[layout]
    }

    fn intern(&mut self, layout: Layout) -> LayoutId {
        *self
            .map
            .entry(layout.clone())
            .or_insert_with(|| self.arena.alloc(layout))
    }
}
