//! Bounded versioned records and identity discovery; no GC or script pointers.
use super::{AttributeId, AttributeNode, AttributeNodeError as Error, Location};
use crate::{DomString, NodeId, QualName};
use slotmap::SlotMap;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct Store {
    // SlotMap has 32-bit indices. Keep the sum exact even if repeated names
    // exceed usize on Wasm, so removing a record recovers the correct total.
    payload: u128,
    records: SlotMap<AttributeId, AttributeNode>,
    attached: HashMap<(NodeId, QualName), AttributeId>,
}

impl Store {
    pub(super) fn len(&self) -> usize {
        self.records.len()
    }

    pub(super) fn get(&self, id: AttributeId) -> Option<&AttributeNode> {
        self.records.get(id)
    }

    pub(super) fn payload_units(&self) -> usize {
        usize::try_from(self.payload).unwrap_or(usize::MAX)
    }

    fn insert(&mut self, record: AttributeNode) -> AttributeId {
        self.payload += record.payload_units();
        self.records.insert(record)
    }

    pub(super) fn update_location(
        &mut self,
        id: AttributeId,
        update: impl FnOnce(&mut Location) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let record = self.records.get_mut(id).ok_or(Error::InvalidAttribute)?;
        let before = record.location.detached_units();
        let result = update(&mut record.location);
        self.payload = self.payload - before + record.location.detached_units();
        result
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (AttributeId, &AttributeNode)> {
        self.records.iter()
    }

    pub(super) fn find(&self, owner: NodeId, name: &QualName) -> Option<AttributeId> {
        self.attached.get(&(owner, name.clone())).copied()
    }

    pub(super) fn ensure(
        &mut self,
        owner: NodeId,
        name: QualName,
        facade: QualName,
        limit: usize,
    ) -> Result<AttributeId, Error> {
        if let Some(id) = self.find(owner, &name) {
            return Ok(id);
        }
        self.admit(limit)?;
        let id = self.insert(AttributeNode {
            name: facade,
            location: Location::Attached(owner, name.clone()),
        });
        self.attached.insert((owner, name), id);
        Ok(id)
    }

    pub(super) fn create(
        &mut self,
        document: NodeId,
        name: QualName,
        value: DomString,
        limit: usize,
    ) -> Result<AttributeId, Error> {
        self.admit(limit)?;
        Ok(self.insert(AttributeNode {
            name,
            location: Location::Detached { document, value },
        }))
    }

    fn admit(&self, limit: usize) -> Result<(), Error> {
        if self.len() >= limit {
            Err(Error::Limit)
        } else {
            Ok(())
        }
    }

    pub(super) fn detach(
        &mut self,
        owner: NodeId,
        name: &QualName,
        document: NodeId,
        value: DomString,
    ) {
        let Some(id) = self.attached.remove(&(owner, name.clone())) else {
            return;
        };
        let _ = self.update_location(id, |location| {
            *location = Location::Detached { document, value };
            Ok(())
        });
    }

    pub(super) fn attach(
        &mut self,
        id: AttributeId,
        owner: NodeId,
        name: QualName,
    ) -> Result<(), Error> {
        let record = self.records.get(id).ok_or(Error::InvalidAttribute)?;
        if let Location::Attached(previous, _) = record.location {
            return if previous == owner {
                Ok(())
            } else {
                Err(Error::InUse)
            };
        }
        let key = (owner, name.clone());
        if self.attached.contains_key(&key) {
            return Err(Error::InUse);
        }
        self.update_location(id, |location| {
            *location = Location::Attached(owner, name);
            Ok(())
        })?;
        self.attached.insert(key, id);
        Ok(())
    }

    pub(super) fn reclaim(&mut self, live: &HashSet<AttributeId>) -> Vec<AttributeId> {
        let dead: Vec<_> = self
            .records
            .keys()
            .filter(|id| !live.contains(id))
            .collect();
        for &id in &dead {
            self.remove(id);
        }
        dead
    }

    pub(super) fn prune_nodes(&mut self, live: &HashSet<NodeId>) {
        let dead: Vec<_> = self
            .records
            .iter()
            .filter_map(|(id, record)| {
                let owner = match record.location {
                    Location::Attached(owner, _) => owner,
                    Location::Detached { document, .. } => document,
                };
                (!live.contains(&owner)).then_some(id)
            })
            .collect();
        for id in dead {
            self.remove(id);
        }
    }

    fn remove(&mut self, id: AttributeId) {
        let Some(record) = self.records.remove(id) else {
            return;
        };
        self.payload -= record.payload_units();
        if let Location::Attached(owner, name) = record.location {
            let key = (owner, name);
            if self.attached.get(&key) == Some(&id) {
                self.attached.remove(&key);
            }
        }
    }
}

impl AttributeNode {
    fn payload_units(&self) -> u128 {
        let units = |s: &str| s.encode_utf16().count() as u128;
        units(self.name.local.as_ref())
            + units(self.name.ns.as_ref())
            + self
                .name
                .prefix
                .as_ref()
                .map_or(0, |prefix| units(prefix.as_ref()))
            + self.location.detached_units()
    }
}

impl Location {
    fn detached_units(&self) -> u128 {
        match self {
            Self::Attached(..) => 0,
            Self::Detached { value, .. } => value.utf16_len_bound() as u128,
        }
    }
}
