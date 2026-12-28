use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use lpp_hir::{ArenaId, DefId, HirPackage, ModuleId, Symbol, TypeParamId};

use crate::ids::{InferVarId, TypeId, TypeListId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrimitiveType {
    Void,
    Bool,
    Int,
    Float,
    F32,
    String,
    Char,
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    USize,
    ISize,
    RawPtr,
    StrSlice,
    VectorI64x2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Error,
    Never,
    Primitive(PrimitiveType),
    Tuple(TypeListId),
    List(TypeId),
    Map {
        key: TypeId,
        value: TypeId,
    },
    Slice(TypeId),
    Ptr(TypeId),
    Task(TypeId),
    Function {
        parameters: TypeListId,
        result: TypeId,
    },
    Nominal {
        definition: DefId,
        arguments: TypeListId,
    },
    GenericParameter(TypeParamId),
    BoundVariable(u32),
    InferenceVariable(InferVarId),
    UnresolvedName {
        module: ModuleId,
        name: Symbol,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeInterner {
    kinds: Vec<TypeKind>,
    by_kind: HashMap<TypeKind, TypeId>,
    lists: Vec<Arc<[TypeId]>>,
    by_list: HashMap<Arc<[TypeId]>, TypeListId>,
    primitives: PrimitiveIds,
    empty_list: TypeListId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrimitiveIds {
    error: TypeId,
    never: TypeId,
    void: TypeId,
    bool_: TypeId,
    int: TypeId,
    float: TypeId,
    f32_: TypeId,
    string: TypeId,
    char_: TypeId,
    u8_: TypeId,
    u16_: TypeId,
    u32_: TypeId,
    u64_: TypeId,
    i8_: TypeId,
    i16_: TypeId,
    i32_: TypeId,
    usize_: TypeId,
    isize_: TypeId,
    raw_ptr: TypeId,
    str_slice: TypeId,
    vector_i64x2: TypeId,
}

impl TypeInterner {
    #[must_use]
    pub fn new() -> Self {
        let placeholder = TypeId::from_raw(0);
        let list_placeholder = TypeListId::from_raw(0);
        let mut interner = Self {
            kinds: Vec::with_capacity(32),
            by_kind: HashMap::with_capacity(32),
            lists: Vec::with_capacity(16),
            by_list: HashMap::with_capacity(16),
            primitives: PrimitiveIds {
                error: placeholder,
                never: placeholder,
                void: placeholder,
                bool_: placeholder,
                int: placeholder,
                float: placeholder,
                f32_: placeholder,
                string: placeholder,
                char_: placeholder,
                u8_: placeholder,
                u16_: placeholder,
                u32_: placeholder,
                u64_: placeholder,
                i8_: placeholder,
                i16_: placeholder,
                i32_: placeholder,
                usize_: placeholder,
                isize_: placeholder,
                raw_ptr: placeholder,
                str_slice: placeholder,
                vector_i64x2: placeholder,
            },
            empty_list: list_placeholder,
        };
        interner.empty_list = interner
            .intern_list(&[])
            .expect("the first type list fits the compact ID range");
        interner.primitives = PrimitiveIds {
            error: interner
                .intern(TypeKind::Error)
                .expect("primitive types fit the compact ID range"),
            never: interner
                .intern(TypeKind::Never)
                .expect("primitive types fit the compact ID range"),
            void: interner
                .intern(TypeKind::Primitive(PrimitiveType::Void))
                .expect("primitive types fit the compact ID range"),
            bool_: interner
                .intern(TypeKind::Primitive(PrimitiveType::Bool))
                .expect("primitive types fit the compact ID range"),
            int: interner
                .intern(TypeKind::Primitive(PrimitiveType::Int))
                .expect("primitive types fit the compact ID range"),
            float: interner
                .intern(TypeKind::Primitive(PrimitiveType::Float))
                .expect("primitive types fit the compact ID range"),
            f32_: interner
                .intern(TypeKind::Primitive(PrimitiveType::F32))
                .expect("primitive types fit the compact ID range"),
            string: interner
                .intern(TypeKind::Primitive(PrimitiveType::String))
                .expect("primitive types fit the compact ID range"),
            char_: interner
                .intern(TypeKind::Primitive(PrimitiveType::Char))
                .expect("primitive types fit the compact ID range"),
            u8_: interner
                .intern(TypeKind::Primitive(PrimitiveType::U8))
                .expect("primitive types fit the compact ID range"),
            u16_: interner
                .intern(TypeKind::Primitive(PrimitiveType::U16))
                .expect("primitive types fit the compact ID range"),
            u32_: interner
                .intern(TypeKind::Primitive(PrimitiveType::U32))
                .expect("primitive types fit the compact ID range"),
            i8_: interner
                .intern(TypeKind::Primitive(PrimitiveType::I8))
                .expect("primitive types fit the compact ID range"),
            i16_: interner
                .intern(TypeKind::Primitive(PrimitiveType::I16))
                .expect("primitive types fit the compact ID range"),
            i32_: interner
                .intern(TypeKind::Primitive(PrimitiveType::I32))
                .expect("primitive types fit the compact ID range"),
            str_slice: interner
                .intern(TypeKind::Primitive(PrimitiveType::StrSlice))
                .expect("primitive types fit the compact ID range"),
            vector_i64x2: interner
                .intern(TypeKind::Primitive(PrimitiveType::VectorI64x2))
                .expect("primitive types fit the compact ID range"),
            u64_: interner
                .intern(TypeKind::Primitive(PrimitiveType::U64))
                .expect("primitive types fit the compact ID range"),
            usize_: interner
                .intern(TypeKind::Primitive(PrimitiveType::USize))
                .expect("primitive types fit the compact ID range"),
            isize_: interner
                .intern(TypeKind::Primitive(PrimitiveType::ISize))
                .expect("primitive types fit the compact ID range"),
            raw_ptr: interner
                .intern(TypeKind::Primitive(PrimitiveType::RawPtr))
                .expect("primitive types fit the compact ID range"),
        };
        interner
    }

    pub fn intern(&mut self, kind: TypeKind) -> Result<TypeId, TypeInternerExhausted> {
        if let Some(id) = self.by_kind.get(&kind) {
            return Ok(*id);
        }
        let id = TypeId::from_index(self.kinds.len()).ok_or(TypeInternerExhausted)?;
        self.kinds.push(kind);
        self.by_kind.insert(kind, id);
        Ok(id)
    }

    pub fn intern_list(&mut self, types: &[TypeId]) -> Result<TypeListId, TypeInternerExhausted> {
        if let Some(id) = self.by_list.get(types) {
            return Ok(*id);
        }
        let id = TypeListId::from_index(self.lists.len()).ok_or(TypeInternerExhausted)?;
        let types: Arc<[TypeId]> = Arc::from(types);
        self.lists.push(types.clone());
        self.by_list.insert(types, id);
        Ok(id)
    }

    #[must_use]
    pub fn kind(&self, id: TypeId) -> TypeKind {
        self.kinds[id.index()]
    }

    #[must_use]
    pub fn list(&self, id: TypeListId) -> &[TypeId] {
        &self.lists[id.index()]
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    #[must_use]
    pub fn list_count(&self) -> usize {
        self.lists.len()
    }

    pub fn types(&self) -> impl ExactSizeIterator<Item = (TypeId, TypeKind)> + '_ {
        self.kinds.iter().copied().enumerate().map(|(index, kind)| {
            (
                TypeId::from_index(index).expect("interned type indices fit their ID"),
                kind,
            )
        })
    }

    pub fn type_lists(&self) -> impl ExactSizeIterator<Item = (TypeListId, &[TypeId])> + '_ {
        self.lists.iter().enumerate().map(|(index, types)| {
            (
                TypeListId::from_index(index).expect("interned type-list indices fit their ID"),
                types.as_ref(),
            )
        })
    }

    #[must_use]
    pub const fn error(&self) -> TypeId {
        self.primitives.error
    }

    #[must_use]
    pub const fn never(&self) -> TypeId {
        self.primitives.never
    }

    #[must_use]
    pub const fn primitive(&self, primitive: PrimitiveType) -> TypeId {
        match primitive {
            PrimitiveType::Void => self.primitives.void,
            PrimitiveType::Bool => self.primitives.bool_,
            PrimitiveType::Int => self.primitives.int,
            PrimitiveType::Float => self.primitives.float,
            PrimitiveType::F32 => self.primitives.f32_,
            PrimitiveType::String => self.primitives.string,
            PrimitiveType::Char => self.primitives.char_,
            PrimitiveType::U8 => self.primitives.u8_,
            PrimitiveType::U16 => self.primitives.u16_,
            PrimitiveType::U32 => self.primitives.u32_,
            PrimitiveType::U64 => self.primitives.u64_,
            PrimitiveType::I8 => self.primitives.i8_,
            PrimitiveType::I16 => self.primitives.i16_,
            PrimitiveType::I32 => self.primitives.i32_,
            PrimitiveType::USize => self.primitives.usize_,
            PrimitiveType::ISize => self.primitives.isize_,
            PrimitiveType::RawPtr => self.primitives.raw_ptr,
            PrimitiveType::StrSlice => self.primitives.str_slice,
            PrimitiveType::VectorI64x2 => self.primitives.vector_i64x2,
        }
    }

    #[must_use]
    pub const fn empty_list(&self) -> TypeListId {
        self.empty_list
    }

    #[must_use]
    pub fn display_type(&self, id: TypeId, package: Option<&HirPackage>) -> String {
        self.display_type_inner(id, package, 0)
    }

    fn display_type_inner(&self, id: TypeId, package: Option<&HirPackage>, depth: usize) -> String {
        if depth > 32 {
            return "...".to_owned();
        }
        match self.kind(id) {
            TypeKind::Error => "<error>".to_owned(),
            TypeKind::Never => "Never".to_owned(),
            TypeKind::Primitive(p) => match p {
                PrimitiveType::Void => "Void",
                PrimitiveType::Bool => "Bool",
                PrimitiveType::Int => "Int",
                PrimitiveType::Float => "Float",
                PrimitiveType::F32 => "F32",
                PrimitiveType::String => "Str",
                PrimitiveType::Char => "Char",
                PrimitiveType::U8 => "U8",
                PrimitiveType::U16 => "U16",
                PrimitiveType::U32 => "U32",
                PrimitiveType::U64 => "U64",
                PrimitiveType::I8 => "I8",
                PrimitiveType::I16 => "I16",
                PrimitiveType::I32 => "I32",
                PrimitiveType::USize => "USize",
                PrimitiveType::ISize => "ISize",
                PrimitiveType::RawPtr => "RawPtr",
                PrimitiveType::StrSlice => "StrSlice",
                PrimitiveType::VectorI64x2 => "VectorI64x2",
            }
            .to_owned(),
            TypeKind::Tuple(list) => {
                let elems: Vec<String> = self
                    .list(list)
                    .iter()
                    .map(|&e| self.display_type_inner(e, package, depth + 1))
                    .collect();
                if elems.len() == 1 {
                    format!("({},)", elems[0])
                } else {
                    format!("({})", elems.join(", "))
                }
            }
            TypeKind::List(elem) => {
                format!(
                    "List[{}]",
                    self.display_type_inner(elem, package, depth + 1)
                )
            }
            TypeKind::Map { key, value } => format!(
                "Map[{}, {}]",
                self.display_type_inner(key, package, depth + 1),
                self.display_type_inner(value, package, depth + 1)
            ),
            TypeKind::Slice(elem) => {
                format!(
                    "Slice[{}]",
                    self.display_type_inner(elem, package, depth + 1)
                )
            }
            TypeKind::Ptr(elem) => {
                format!("Ptr[{}]", self.display_type_inner(elem, package, depth + 1))
            }
            TypeKind::Task(elem) => {
                format!(
                    "Task[{}]",
                    self.display_type_inner(elem, package, depth + 1)
                )
            }
            TypeKind::Function { parameters, result } => {
                let params: Vec<String> = self
                    .list(parameters)
                    .iter()
                    .map(|&p| self.display_type_inner(p, package, depth + 1))
                    .collect();
                let ret = self.display_type_inner(result, package, depth + 1);
                format!("fn({}) -> {ret}", params.join(", "))
            }
            TypeKind::Nominal {
                definition,
                arguments,
            } => {
                let base = package
                    .and_then(|pkg| pkg.names.definitions.get(definition))
                    .and_then(|def| package.and_then(|pkg| pkg.names.symbols.resolve(def.name)))
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Type#{}", definition.raw()));
                let args = self.list(arguments);
                if args.is_empty() {
                    base
                } else {
                    let rendered: Vec<String> = args
                        .iter()
                        .map(|&a| self.display_type_inner(a, package, depth + 1))
                        .collect();
                    format!("{base}[{}]", rendered.join(", "))
                }
            }
            TypeKind::GenericParameter(param) => package
                .and_then(|pkg| pkg.type_parameters.get(param))
                .and_then(|tp| package.and_then(|pkg| pkg.names.symbols.resolve(tp.name)))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("T{}", param.raw())),
            TypeKind::BoundVariable(idx) => format!("T{idx}"),
            TypeKind::InferenceVariable(var) => format!("?T{}", var.raw()),
            TypeKind::UnresolvedName { name, .. } => package
                .and_then(|pkg| pkg.names.symbols.resolve(name))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("<unresolved:{}>", name.index())),
        }
    }
}

impl Default for TypeInterner {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeInternerExhausted;

impl fmt::Display for TypeInternerExhausted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("type interner exhausted its compact ID space")
    }
}

impl std::error::Error for TypeInternerExhausted {}
