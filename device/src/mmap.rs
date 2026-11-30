//! Active guest mappings.
//!
//! One entry per live `NV_ESC_RM_MAP_MEMORY`, keyed by the SHM offset that was
//! written back into `pLinearAddress`. The guest library stores that value and
//! echoes it in `NV_ESC_RM_UNMAP_MEMORY`, which gives an unambiguous lookup key
//! without handing the guest a host address.
//!
//! The entry owns the `ShmRegion`, because releasing a mapping means two things
//! that must not come apart: restoring the SHM backing, and returning the
//! extent to its zone. Doing only the first is what made the allocator leak.

use std::collections::HashMap;

use crate::shm::ShmRegion;

/// One live mapping.
#[derive(Debug, Clone, Copy)]
pub struct MmapEntry {
    /// The host's `pLinearAddress`, substituted back in on unmap.
    pub host_p_linear_address: u64,
    /// Length the guest asked for, before page rounding.
    pub shm_length: u64,
    pub h_client: u32,
    pub h_memory: u32,
    /// The guest handle whose host fd carries this mapping.
    ///
    /// A host fd is single-use for mapping: once it has carried one,
    /// `NV_ESC_RM_MAP_MEMORY` on it again is refused with NV_ERR_STATE_IN_USE,
    /// even after the unmap and free both succeed. The mapping therefore
    /// belongs to the fd for the fd's whole life, and closing the fd is a
    /// perfectly normal way to release it -- CUDA never unmaps at all, it just
    /// exits.
    pub map_fd_handle: u64,
    /// What to hand back to the SHM allocator when this mapping goes away.
    pub region: ShmRegion,
}

/// Live mappings, indexed by SHM offset, plus guest virtual address aliases
/// recorded by `NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO`.
#[derive(Default)]
pub struct MmapContext {
    entries: HashMap<u64, MmapEntry>,
    guest_aliases: HashMap<u64, u64>,
}

impl MmapContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, shm_offset: u64, entry: MmapEntry) {
        self.entries.insert(shm_offset, entry);
    }

    pub fn remove(&mut self, addr_or_shm_offset: u64) -> Option<MmapEntry> {
        let shm_offset = if self.entries.contains_key(&addr_or_shm_offset) {
            addr_or_shm_offset
        } else {
            self.guest_aliases.remove(&addr_or_shm_offset)?
        };
        let entry = self.entries.remove(&shm_offset)?;
        self.guest_aliases.retain(|_, v| *v != shm_offset);
        Some(entry)
    }

    /// Record a guest virtual address alias for an active `(hClient, hMemory)`
    /// mapping so `NV_ESC_RM_UNMAP_MEMORY` can look it up either by SHM offset
    /// or by the updated guest VA.
    pub fn record_alias(
        &mut self,
        h_client: u32,
        h_memory: u32,
        old_addr: u64,
        guest_va: u64,
    ) -> Option<u64> {
        let shm_offset = if self.entries.contains_key(&old_addr) {
            old_addr
        } else if let Some(&offset) = self.guest_aliases.get(&old_addr) {
            offset
        } else {
            *self
                .entries
                .iter()
                .find(|(_, e)| e.h_client == h_client && e.h_memory == h_memory)?
                .0
        };
        self.guest_aliases.insert(guest_va, shm_offset);
        Some(shm_offset)
    }

    /// Look up an active mapping by SHM offset or recorded guest VA alias.
    pub fn find_by_addr(&self, addr_or_shm_offset: u64) -> Option<&MmapEntry> {
        let shm_offset = if self.entries.contains_key(&addr_or_shm_offset) {
            addr_or_shm_offset
        } else {
            *self.guest_aliases.get(&addr_or_shm_offset)?
        };
        self.entries.get(&shm_offset)
    }

    /// The mapping at a window offset.
    pub fn find_by_offset(&self, shm_offset: u64) -> Option<&MmapEntry> {
        self.entries.get(&shm_offset)
    }

    /// The mapping made on a given descriptor.
    ///
    /// This is the lookup the mmap path needs, and not `find_by_offset`. The
    /// guest driver sends `vma->vm_pgoff` as the offset, and the userspace
    /// library maps at offset 0 -- it does not quote the cookie written into
    /// pLinearAddress. What identifies the mapping is the descriptor the mmap
    /// arrives on, which works because a host fd is single-use for mapping, so
    /// at most one mapping exists per fd.
    pub fn find_by_fd_handle(&self, fd_handle: u64) -> Option<&MmapEntry> {
        self.entries.values().find(|e| e.map_fd_handle == fd_handle)
    }

    /// Take every mapping, leaving the table empty. Used at teardown, where a
    /// guest process that exited without unmapping is the normal case.
    pub fn drain(&mut self) -> Vec<MmapEntry> {
        self.guest_aliases.clear();
        self.entries.drain().map(|(_, e)| e).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Take every mapping carried by one guest handle.
    ///
    /// Closing a device fd releases its mappings, and for some clients that is
    /// the only way they are ever released: a CUDA run makes 29 mappings and
    /// issues no unmap at all. Without this the extents survive until VM
    /// teardown, so each run permanently costs the write-combine zone ~68 MiB.
    pub fn take_for_fd(&mut self, fd_handle: u64) -> Vec<MmapEntry> {
        let keys: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.map_fd_handle == fd_handle)
            .map(|(k, _)| *k)
            .collect();
        self.guest_aliases.retain(|_, v| !keys.contains(v));
        keys.into_iter()
            .filter_map(|k| self.entries.remove(&k))
            .collect()
    }

    /// Whether this handle already carries a mapping.
    pub fn fd_has_mapping(&self, fd_handle: u64) -> bool {
        self.entries.values().any(|e| e.map_fd_handle == fd_handle)
    }

    /// Find the mapping for a given client/memory pair.
    ///
    /// `NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO` sends an address the guest knows,
    /// which never matches a host address, so the host `pLinearAddress` has to
    /// be recovered by identity instead.
    pub fn find_by_object(&self, h_client: u32, h_memory: u32) -> Option<&MmapEntry> {
        self.entries
            .values()
            .find(|e| e.h_client == h_client && e.h_memory == h_memory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shm::PgprotKind;

    fn sample_entry(offset: u64, h_client: u32, h_memory: u32, fd: u64) -> MmapEntry {
        MmapEntry {
            host_p_linear_address: 0xdead_beef,
            shm_length: 0x10000,
            h_client,
            h_memory,
            map_fd_handle: fd,
            region: ShmRegion {
                offset,
                length: 0x10000,
                pgprot: PgprotKind::WriteBack,
            },
        }
    }

    #[test]
    fn guest_alias_resolves_and_cleans_up_on_remove() {
        let mut ctx = MmapContext::new();
        ctx.insert(0x2000, sample_entry(0x2000, 0xc1, 0x10, 5));

        assert_eq!(
            ctx.record_alias(0xc1, 0x10, 0x2000, 0x7f00_1234_0000),
            Some(0x2000)
        );
        assert_eq!(
            ctx.find_by_addr(0x7f00_1234_0000).map(|e| e.region.offset),
            Some(0x2000)
        );

        let removed = ctx.remove(0x7f00_1234_0000).expect("alias should remove");
        assert_eq!(removed.region.offset, 0x2000);
        assert!(ctx.is_empty());
        assert!(ctx.find_by_addr(0x7f00_1234_0000).is_none());
    }

    #[test]
    fn take_for_fd_clears_guest_aliases() {
        let mut ctx = MmapContext::new();
        ctx.insert(0x4000, sample_entry(0x4000, 0xc1, 0x20, 7));
        assert_eq!(
            ctx.record_alias(0xc1, 0x20, 0, 0x7f00_5678_0000),
            Some(0x4000)
        );
        let taken = ctx.take_for_fd(7);
        assert_eq!(taken.len(), 1);
        assert!(ctx.find_by_addr(0x7f00_5678_0000).is_none());
    }
}
