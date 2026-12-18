//! [`DryMap`], in a module of its own: its fields are private here, so
//! engine code writes the map only through [`DryMap::insert`], which notes a
//! watched key's arrival (`flush_recorded_delegations` skips its pass over
//! the pending delegations until one arrived).

use super::{Artifacts, ConfiguredTargetKey, KeyMap};

/// [`ActionPlanning::dry`](super::ActionPlanning::dry): the planned keys' files. It notes whether a
/// key it watches was inserted: [`Engine::flush_delegations`](super::Engine::flush_delegations) watches the
/// owners of the pending delegations and passes over them again only when
/// one arrived (a pass otherwise flushes nothing). Reads go through
/// `Deref`; every write is an insert here (no `DerefMut`).
#[derive(Default)]
pub(super) struct DryMap {
    map: KeyMap<Artifacts>,
    /// The keys whose insert sets `arrived`.
    watched: crate::fast_hash::FxHashSet<ConfiguredTargetKey>,
    /// A watched key was inserted since [`Self::take_arrived`].
    arrived: bool,
}

impl std::ops::Deref for DryMap {
    type Target = KeyMap<Artifacts>;
    fn deref(&self) -> &KeyMap<Artifacts> {
        &self.map
    }
}

impl DryMap {
    pub(super) fn insert(
        &mut self,
        key: ConfiguredTargetKey,
        artifacts: Artifacts,
    ) -> Option<Artifacts> {
        if !self.arrived && !self.watched.is_empty() && self.watched.contains(&key) {
            self.arrived = true;
        }
        self.map.insert(key, artifacts)
    }

    pub(super) fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
    }

    /// Watch exactly `keys` from now on.
    pub(super) fn watch_only<'k>(
        &mut self,
        keys: impl IntoIterator<Item = &'k ConfiguredTargetKey>,
    ) {
        self.watched.clear();
        self.watched.extend(keys.into_iter().cloned());
    }

    /// Whether a watched key was inserted since the last call.
    pub(super) fn take_arrived(&mut self) -> bool {
        std::mem::take(&mut self.arrived)
    }

    /// Whether a watched key was inserted since [`Self::take_arrived`].
    #[cfg(test)]
    pub(super) fn arrived(&self) -> bool {
        self.arrived
    }

    /// How many keys are watched.
    #[cfg(test)]
    pub(super) fn watched(&self) -> usize {
        self.watched.len()
    }
}
