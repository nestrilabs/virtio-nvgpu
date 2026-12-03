//! Pointers inside an RM control's parameters.
//!
//! For most controls the parameter block is flat and the backend's job is to
//! hand RM a copy of it. For the ones in `abi::rmctrl` it is not: the block
//! holds an `NvP64`, and RM copies through it from the caller's address space
//! before and after the control runs. The caller is this process, so a guest's
//! value in that field is an address RM reads and writes in the backend's
//! memory -- the open item from v0.1.1.
//!
//! Nothing a guest puts in such a field is forwarded. For every pointer the
//! table describes:
//!
//! * the length comes from the backend's own reading of the count field, in
//!   the guest's block, and is bounded;
//! * the buffer is the backend's, zeroed before use;
//! * the guest's bytes are copied in, from a segment of the deep block, only
//!   where RM reads the buffer;
//! * the guest's own value goes back into the field before the reply, because
//!   userspace compares what it gets back with what it passed.
//!
//! A control the table cannot describe is refused. The refusal is RM's own
//! `NV_ERR_NOT_SUPPORTED`, written into the status word of the parameter
//! block, with the ioctl itself succeeding: a driver that asks for a feature
//! and gets an errno where it expects a status does not fall back, it hangs.

use abi::rmctrl::{MAX_EMBEDDED_BYTES, RmCtrlEntry};
use protocol::segments::Segments;

use crate::guarded::{GuardPool, Lease};

/// Status codes, from `nvstatuscodes.h`.
pub(super) const NV_ERR_NOT_SUPPORTED: u32 = 0x56;
pub(super) const NV_ERR_NO_MEMORY: u32 = 0x51;

/// Every embedded pointer of one call together. Bounds what a single control
/// can ask the backend to hold, whatever its count fields say.
const MAX_TOTAL_BYTES: usize = 2 * MAX_EMBEDDED_BYTES;

/// One pointer of a control, resolved against the block the guest sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot {
    pub ptr_offset: usize,
    /// What RM will copy, from the count field in the guest's own block.
    pub len: usize,
    pub copy_in: bool,
    pub copy_out: bool,
}

/// What a control's pointers need, or the status to refuse it with.
///
/// Pure: it reads the guest's block and the table and decides. Everything that
/// allocates or copies is in [`Embedded::install`], so the decisions can be
/// tested without a host driver.
/// What the guest sent for one pointer, from either encoding.
///
/// A guest from v0.1 describes one pointer in the request struct itself; a
/// v0.2 guest sends a segment per pointer. Both are read here, so a backend
/// ahead of the guest module in a rootfs serves the call rather than refusing
/// it -- which is a stale image, the commonest thing to have, and it used to
/// show up as a Vulkan error several layers from the cause.
fn sent<'b>(
    segs: Option<Segments<'b>>,
    legacy: Option<(usize, &'b [u8])>,
    ptr_offset: usize,
) -> Option<(&'b [u8], Source)> {
    segs.and_then(|s| s.find(ptr_offset as u32))
        .map(|b| (b, Source::Segment))
        .or_else(|| {
            legacy
                .filter(|(off, _)| *off == ptr_offset)
                .map(|(_, b)| (b, Source::Legacy))
        })
}

/// Which encoding a guest's bytes arrived in, which is also how far its own
/// idea of their length can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// A segment table, from a guest reading this same table.
    Segment,
    /// The single pointer a v0.1 guest describes in the request struct.
    Legacy,
}

pub(super) fn plan(
    entry: &RmCtrlEntry,
    params: &[u8],
    segs: Option<Segments<'_>>,
    legacy: Option<(usize, &[u8])>,
) -> Result<Vec<Slot>, u32> {
    if entry.refuse {
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    // The offsets in the table are the release's struct. A block shorter than
    // that cannot be read with them, and reading it anyway is how a count
    // comes out of whatever follows the block in memory.
    if params.len() < entry.params_size {
        return Err(NV_ERR_NOT_SUPPORTED);
    }

    let mut slots = Vec::with_capacity(entry.ptrs.len());
    let mut total = 0usize;
    for p in entry.ptrs {
        // A null pointer is RM's own "nothing here": `RMAPI_PARAM_COPY_INIT`
        // sizes the copy to zero and the control reads the field's null-ness
        // in its own right. It stays null.
        let guest = u64::from_le_bytes(
            params[p.ptr_offset..p.ptr_offset + 8]
                .try_into()
                .expect("params_size covers the pointer field"),
        );
        if guest == 0 {
            continue;
        }

        let Some(len) = p.bytes(params) else {
            // The count is one a guest wrote. Over the bound, or in a field
            // the block is too short for, it is refused rather than clamped:
            // a clamped buffer and RM's own idea of the length are a write
            // past the end of ours.
            return Err(NV_ERR_NOT_SUPPORTED);
        };
        total = total.saturating_add(len);
        if total > MAX_TOTAL_BYTES {
            return Err(NV_ERR_NOT_SUPPORTED);
        }

        if p.copy_in && len > 0 {
            match sent(segs, legacy, p.ptr_offset) {
                // A segment comes from a guest deriving its length from this
                // same table, from the same count in the same field. It
                // matches exactly or the two halves disagree about the layout,
                // which is not something to resolve by taking the smaller
                // number.
                Some((bytes, Source::Segment)) if bytes.len() == len => {}
                Some((_, Source::Segment)) | None => return Err(NV_ERR_NOT_SUPPORTED),

                // A v0.1 guest derived its length from a table of its own, and
                // for some controls derived it differently: it sends
                // `engineCount` bytes where this table reads `engineCount`
                // four-byte entries, or for NV2080_CTRL_CMD_GPU_GET_ENGINES
                // (`0x20800123`) sends `engineCount * 8` (`info_style = true` in
                // `nvgpu_v1v2_rewrites.h`) where this table reads `engineCount * 4`.
                // Refusing that loses the control, and the module in a guest's
                // rootfs cannot be fixed after the fact.
                Some((bytes, Source::Legacy))
                    if bytes.len() <= len || (entry.cmd == 0x20800123 && bytes.len() == len * 2) => {}
                Some((_, Source::Legacy)) => return Err(NV_ERR_NOT_SUPPORTED),
            }
        }

        slots.push(Slot {
            ptr_offset: p.ptr_offset,
            len,
            copy_in: p.copy_in,
            copy_out: p.copy_out,
        });
    }
    Ok(slots)
}

/// Whether the reply the guest left room for holds what RM will write back.
///
/// The guest sizes its deep block from the same tables, so this is an
/// agreement check rather than a limit. It disagreeing means the two halves
/// read the call differently, and the call is refused rather than answered
/// with a piece of what RM produced.
pub(super) fn reply_fits(slots: &[Slot], have: usize, segmented: bool) -> bool {
    let lens: Vec<usize> = slots
        .iter()
        .filter(|s| s.copy_out && s.len > 0)
        .map(|s| s.len)
        .collect();
    if lens.is_empty() {
        // Nothing goes back this way, so a guest that sent no deep block at
        // all -- every pointer null, as a sizing call makes them -- is fine.
        return true;
    }
    if !segmented {
        // A v0.1 guest copies the deep block straight back to its one pointer,
        // so there can be only one buffer and it goes back raw.
        return lens.len() == 1 && lens[0] <= have;
    }
    protocol::segments::encoded_len(&lens).is_some_and(|n| n <= have)
}

/// The buffers one call's pointers address, held until the ioctl returns.
pub(super) struct Embedded<'a> {
    bufs: Vec<(Slot, Lease<'a>, [u8; 8])>,
}

impl<'a> Embedded<'a> {
    /// Give every pointer in `params` a buffer of this process's.
    ///
    /// `params` is the backend's copy of the guest's block, and comes back
    /// with host addresses in the pointer fields. The guest's own values are
    /// kept here and go back in [`Embedded::restore`].
    pub fn install(
        slots: &[Slot],
        params: &mut [u8],
        segs: Option<Segments<'_>>,
        legacy: Option<(usize, &[u8])>,
        pool: &'a std::cell::RefCell<GuardPool>,
    ) -> Result<Self, u32> {
        let mut bufs = Vec::with_capacity(slots.len());
        for &slot in slots {
            // A pointer RM copies nothing through still has to be an address
            // of ours rather than the guest's: the control may read whether
            // the field is null, and a guest address in it is the thing this
            // whole path exists to prevent.
            let mut buf = GuardPool::lease(pool, slot.len.max(1)).ok_or(NV_ERR_NO_MEMORY)?;
            buf.as_mut_slice().fill(0);

            if slot.copy_in
                && let Some((bytes, _)) = sent(segs, legacy, slot.ptr_offset)
            {
                // `plan` guarantees `bytes.len() <= slot.len`, except for the
                // v0.1 `0x20800123` (`info_style = true`) over-read where only
                // the leading `slot.len` bytes hold the caller's u32 array.
                let n = bytes.len().min(slot.len);
                buf.as_mut_slice()[..n].copy_from_slice(&bytes[..n]);
            }

            let saved: [u8; 8] = params[slot.ptr_offset..slot.ptr_offset + 8]
                .try_into()
                .expect("plan checked the block covers every pointer field");
            let host = buf.as_mut_ptr() as u64;
            params[slot.ptr_offset..slot.ptr_offset + 8].copy_from_slice(&host.to_le_bytes());
            bufs.push((slot, buf, saved));
        }
        Ok(Self { bufs })
    }

    /// Put the guest's own pointer values back, before the block is replied
    /// with. A host address there is both meaningless to the caller and this
    /// process's layout.
    pub fn restore(&self, params: &mut [u8]) {
        for (slot, _, saved) in &self.bufs {
            params[slot.ptr_offset..slot.ptr_offset + 8].copy_from_slice(saved);
        }
    }

    /// What goes back to the guest: one segment per pointer RM wrote.
    pub fn reply(&self) -> Vec<(u32, &[u8])> {
        self.bufs
            .iter()
            .filter(|(s, _, _)| s.copy_out && s.len > 0)
            .map(|(s, b, _)| (s.ptr_offset as u32, &b.as_slice()[..s.len]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi::rmctrl::{Count, EmbeddedPtr};

    /// A block of `n` bytes with a count of `count` at offset 0 and a non-null
    /// pointer at `ptr_offset`.
    fn block(n: usize, count: u32, ptr_offset: usize) -> Vec<u8> {
        let mut p = vec![0u8; n];
        p[0..4].copy_from_slice(&count.to_le_bytes());
        p[ptr_offset..ptr_offset + 8].copy_from_slice(&0xdead_beef_u64.to_le_bytes());
        p
    }

    fn entry(ptrs: &'static [EmbeddedPtr], params_size: usize) -> RmCtrlEntry {
        RmCtrlEntry {
            cmd: 0x0041_0110,
            params_size,
            ptrs,
            refuse: false,
        }
    }

    /// The wire form of some segments, as a guest sends them.
    fn wire(buf: &mut [u8], segments: &[(u32, &[u8])]) -> usize {
        protocol::segments::encode(buf, segments).expect("encodes")
    }

    static LIST: &[EmbeddedPtr] = &[EmbeddedPtr {
        ptr_offset: 8,
        count: Count::Field {
            offset: 0,
            width: 4,
        },
        elem_size: 8,
        copy_in: true,
        copy_out: true,
    }];

    #[test]
    fn a_length_comes_from_the_count_the_guest_sent() {
        let e = entry(LIST, 16);
        let p = block(16, 3, 8);
        let mut w = [0u8; 128];
        let n = wire(&mut w, &[(8, &[0u8; 24])]);
        let s = Segments::parse(&w[..n]).unwrap();
        assert_eq!(
            plan(&e, &p, Some(s), None).unwrap(),
            vec![Slot {
                ptr_offset: 8,
                len: 24,
                copy_in: true,
                copy_out: true
            }]
        );
    }

    #[test]
    fn a_refused_control_is_not_supported() {
        let e = RmCtrlEntry {
            cmd: 0x2080_1336,
            params_size: 0,
            ptrs: &[],
            refuse: true,
        };
        assert_eq!(plan(&e, &[0u8; 64], None, None), Err(NV_ERR_NOT_SUPPORTED));
    }

    #[test]
    fn a_block_shorter_than_the_release_struct_is_refused() {
        let e = entry(LIST, 16);
        assert_eq!(plan(&e, &[0u8; 12], None, None), Err(NV_ERR_NOT_SUPPORTED));
    }

    /// The count is a guest's number. This is the case the table exists for.
    #[test]
    fn an_enormous_count_is_refused_rather_than_allocated() {
        let e = entry(LIST, 16);
        let p = block(16, u32::MAX, 8);
        assert_eq!(plan(&e, &p, None, None), Err(NV_ERR_NOT_SUPPORTED));
    }

    #[test]
    fn a_null_pointer_stays_null_and_asks_for_nothing() {
        let e = entry(LIST, 16);
        let mut p = block(16, 3, 8);
        p[8..16].fill(0);
        assert_eq!(plan(&e, &p, None, None).unwrap(), vec![]);
    }

    #[test]
    fn a_segment_longer_than_the_count_is_refused() {
        let e = entry(LIST, 16);
        let p = block(16, 1, 8);
        let mut wire = [0u8; 64];
        let n = protocol::segments::encode(&mut wire, &[(8, &[7u8; 16])]).unwrap();
        let s = Segments::parse(&wire[..n]).unwrap();
        assert_eq!(plan(&e, &p, Some(s), None), Err(NV_ERR_NOT_SUPPORTED));
    }

    /// Several pointers, each with its own count, is the shape that one
    /// `deep_ptr_offset` could not describe.
    #[test]
    fn two_pointers_each_get_their_own_length() {
        static TWO: &[EmbeddedPtr] = &[
            EmbeddedPtr {
                ptr_offset: 8,
                count: Count::Field {
                    offset: 0,
                    width: 4,
                },
                elem_size: 1,
                copy_in: true,
                copy_out: false,
            },
            EmbeddedPtr {
                ptr_offset: 24,
                count: Count::Fixed(4),
                elem_size: 4,
                copy_in: false,
                copy_out: true,
            },
        ];
        let e = entry(TWO, 32);
        let mut p = block(32, 10, 8);
        p[24..32].copy_from_slice(&0xcafe_u64.to_le_bytes());
        let mut w = [0u8; 128];
        let n = wire(&mut w, &[(8, &[1u8; 10])]);
        let s = Segments::parse(&w[..n]).unwrap();

        let slots = plan(&e, &p, Some(s), None).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].len, 10);
        assert!(slots[0].copy_in && !slots[0].copy_out);
        assert_eq!(slots[1].len, 16);
        assert!(!slots[1].copy_in && slots[1].copy_out);
    }

    #[test]
    fn the_buffers_are_this_process_and_the_guest_gets_its_own_value_back() {
        let pool = std::cell::RefCell::new(GuardPool::default());
        let e = entry(LIST, 16);
        let mut p = block(16, 2, 8);
        let guest = p[8..16].to_vec();

        let mut w = [0u8; 64];
        let mut want = [0u8; 16];
        want[..4].copy_from_slice(&[1, 2, 3, 4]);
        let n = wire(&mut w, &[(8, &want)]);
        let s = Segments::parse(&w[..n]).unwrap();

        let slots = plan(&e, &p, Some(s), None).unwrap();
        let emb = Embedded::install(&slots, &mut p, Some(s), None, &pool).unwrap();

        // The field now holds an address of ours, not the guest's.
        let host = u64::from_le_bytes(p[8..16].try_into().unwrap());
        assert_ne!(host, 0xdead_beef);
        assert_ne!(host, 0);

        // What RM would read: the guest's four bytes, then zeroes to the
        // length the count asked for.
        let out = emb.reply();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, 8);
        assert_eq!(out[0].1, &[1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        emb.restore(&mut p);
        assert_eq!(&p[8..16], &guest[..]);
    }

    /// A guest module from v0.1 sends one pointer in the request struct. The
    /// bytes still reach RM, and the buffer is still the backend's.
    #[test]
    fn the_old_single_pointer_encoding_is_read_as_a_segment() {
        let pool = std::cell::RefCell::new(GuardPool::default());
        let e = entry(LIST, 16);
        let mut p = block(16, 2, 8);
        let mut guest_bytes = [0u8; 16];
        guest_bytes[..4].copy_from_slice(&[5, 6, 7, 8]);

        let slots = plan(&e, &p, None, Some((8, &guest_bytes))).unwrap();
        assert_eq!(slots[0].len, 16);
        let emb = Embedded::install(&slots, &mut p, None, Some((8, &guest_bytes)), &pool).unwrap();
        assert_eq!(&emb.reply()[0].1[..4], &[5, 6, 7, 8]);

        // Bytes offered for a pointer the control does not have are not bytes
        // for the pointer it does have: the call is refused rather than served
        // with zeroes where RM reads.
        let p2 = block(16, 2, 8);
        assert_eq!(
            plan(&e, &p2, None, Some((999, &guest_bytes))),
            Err(NV_ERR_NOT_SUPPORTED)
        );
    }

    /// Short, or missing altogether. Both used to be zero-filled, which gave
    /// the caller an answer RM computed from data the guest never sent.
    /// The case that cost an encode probe its NVENC: a v0.1 module sends
    /// `engineCount` bytes where this table reads `engineCount` four-byte
    /// entries, and refusing it loses the control on a guest nobody can patch.
    #[test]
    fn a_short_block_from_a_v0_1_guest_is_served_rather_than_refused() {
        let pool = std::cell::RefCell::new(GuardPool::default());
        let e = entry(LIST, 16);
        let mut p = block(16, 2, 8); // this table says 2 x 8 = 16 bytes
        let short = [9u8, 9]; // what a v0.1 guest sent

        let slots = plan(&e, &p, None, Some((8, &short))).expect("served");
        assert_eq!(slots[0].len, 16);
        let emb = Embedded::install(&slots, &mut p, None, Some((8, &short)), &pool).unwrap();
        assert_eq!(&emb.reply()[0].1[..4], &[9, 9, 0, 0]);

        // More than the table's length is a disagreement either way.
        let long = [9u8; 32];
        assert_eq!(
            plan(&e, &p, None, Some((8, &long))),
            Err(NV_ERR_NOT_SUPPORTED)
        );

        // Except 0x20800123 (GPU_GET_ENGINES), where the v0.1 rewrite table
        // has info_style=true (count * 8) for a u32 list (count * 4).
        let get_engines = RmCtrlEntry {
            cmd: 0x20800123,
            params_size: 16,
            refuse: false,
            ptrs: &[EmbeddedPtr {
                ptr_offset: 8,
                count: Count::Field {
                    offset: 0,
                    width: 4,
                },
                elem_size: 4,
                copy_in: true,
                copy_out: true,
            }],
        };
        let mut p_eng = block(16, 2, 8);
        let mut legacy_eng = [0u8; 16];
        legacy_eng[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let slots = plan(&get_engines, &p_eng, None, Some((8, &legacy_eng))).expect("served");
        assert_eq!(slots[0].len, 8);
        let emb = Embedded::install(&slots, &mut p_eng, None, Some((8, &legacy_eng)), &pool)
            .expect("install");
        assert_eq!(emb.reply()[0].1, &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_segment_the_count_does_not_match_is_refused() {
        let e = entry(LIST, 16);
        let p = block(16, 2, 8);
        let mut w = [0u8; 64];
        let n = wire(&mut w, &[(8, &[7u8; 8])]);
        let s = Segments::parse(&w[..n]).unwrap();
        assert_eq!(plan(&e, &p, Some(s), None), Err(NV_ERR_NOT_SUPPORTED));
        // Nothing sent at all is refused whichever guest it came from.
        assert_eq!(plan(&e, &p, None, None), Err(NV_ERR_NOT_SUPPORTED));
    }

    #[test]
    fn a_sizing_call_needs_no_room_and_a_short_reply_does_not_fit() {
        assert!(reply_fits(&[], 0, true));
        let out = Slot {
            ptr_offset: 8,
            len: 64,
            copy_in: false,
            copy_out: true,
        };
        assert!(!reply_fits(&[out], 8, true));
        assert!(reply_fits(&[out], 1024, true));
        // Unsegmented, the one buffer goes back raw and needs only its own room.
        assert!(reply_fits(&[out], 64, false));
        assert!(!reply_fits(&[out], 63, false));
        // A pointer RM never writes back needs no room either.
        let inp = Slot {
            copy_out: false,
            copy_in: true,
            ..out
        };
        assert!(reply_fits(&[inp], 0, true));
    }

    #[test]
    fn a_pointer_rm_only_writes_is_not_filled_from_the_guest() {
        static OUT_ONLY: &[EmbeddedPtr] = &[EmbeddedPtr {
            ptr_offset: 8,
            count: Count::Fixed(2),
            elem_size: 4,
            copy_in: false,
            copy_out: true,
        }];
        let pool = std::cell::RefCell::new(GuardPool::default());
        let e = entry(OUT_ONLY, 16);
        let mut p = block(16, 0, 8);

        let mut wire = [0u8; 64];
        let n = protocol::segments::encode(&mut wire, &[(8, &[0xffu8; 8])]).unwrap();
        let s = Segments::parse(&wire[..n]).unwrap();

        let slots = plan(&e, &p, Some(s), None).unwrap();
        let emb = Embedded::install(&slots, &mut p, Some(s), None, &pool).unwrap();
        assert_eq!(emb.reply()[0].1, &[0u8; 8]);
    }
}
