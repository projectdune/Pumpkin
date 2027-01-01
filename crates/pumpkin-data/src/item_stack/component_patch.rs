use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::data_component::DataComponent;
use crate::data_component_impl::DataComponentImpl;

/// One changed component of an item, or `None` where the component is removed.
pub type ComponentPatchEntry = (DataComponent, Option<Box<dyn DataComponentImpl>>);

/// The components in which an item stack differs from its item type.
///
/// Stacks are copied all the time: every open screen compares every slot with what the
/// client last saw, each tick. The entries (names, lore) are what makes such a copy
/// expensive, so copies share them until one of the copies changes them. Reading and
/// writing work as on the `Vec` this dereferences to.
#[derive(Clone, Default)]
#[expect(
    clippy::rc_buffer,
    reason = "a stack that is the only owner adds and removes entries in place"
)]
pub struct ComponentPatch(Option<Arc<Vec<ComponentPatchEntry>>>);

impl ComponentPatch {
    /// A patch without entries.
    pub const EMPTY: Self = Self(None);

    /// Whether both patches use the same entries in memory, so they must be equal.
    /// `false` says nothing about whether they are.
    #[must_use]
    pub fn is_shared_with(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(entries), Some(other)) => Arc::ptr_eq(entries, other),
            (None, None) => true,
            _ => false,
        }
    }
}

impl Deref for ComponentPatch {
    type Target = Vec<ComponentPatchEntry>;

    fn deref(&self) -> &Self::Target {
        static NO_ENTRIES: Vec<ComponentPatchEntry> = Vec::new();
        self.0.as_deref().unwrap_or(&NO_ENTRIES)
    }
}

impl DerefMut for ComponentPatch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(self.0.get_or_insert_default())
    }
}

impl From<Vec<ComponentPatchEntry>> for ComponentPatch {
    fn from(entries: Vec<ComponentPatchEntry>) -> Self {
        Self((!entries.is_empty()).then(|| Arc::new(entries)))
    }
}

impl<'a> IntoIterator for &'a ComponentPatch {
    type Item = &'a ComponentPatchEntry;
    type IntoIter = std::slice::Iter<'a, ComponentPatchEntry>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut ComponentPatch {
    type Item = &'a mut ComponentPatchEntry;
    type IntoIter = std::slice::IterMut<'a, ComponentPatchEntry>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
