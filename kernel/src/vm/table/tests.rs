extern crate std;

use std::{boxed::Box, cell::Cell, collections::BTreeMap, vec::Vec};

use super::{AddressSpaceBuilder, VmError};
use crate::{
    memory::frame::{FrameAllocator, FrameError, FrameSource, FrameStats, PhysFrame},
    vm::{FrameStore, PageFlags, PhysAddr, VirtAddr, VirtPage},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestStoreError {
    MissingFrame,
    IndexOutOfBounds,
    RangeOutOfBounds,
    InjectedFailure,
}

#[derive(Default)]
struct TestFrameStore {
    frames: BTreeMap<usize, Box<[u8; 4096]>>,
    zeroes: usize,
    reads: Cell<usize>,
    writes: usize,
    fail_zero_frame: Option<usize>,
    fail_read_u64: Option<usize>,
    fail_write: Option<usize>,
}

impl TestFrameStore {
    fn fail_on_write(write: usize) -> Self {
        Self {
            fail_write: Some(write),
            ..Self::default()
        }
    }

    fn fail_on_zero_frame(zero: usize) -> Self {
        Self {
            fail_zero_frame: Some(zero),
            ..Self::default()
        }
    }

    fn fail_on_read_u64(read: usize) -> Self {
        Self {
            fail_read_u64: Some(read),
            ..Self::default()
        }
    }

    fn frame(&self, frame_start: usize) -> Result<&[u8; 4096], TestStoreError> {
        self.frames
            .get(&frame_start)
            .map(Box::as_ref)
            .ok_or(TestStoreError::MissingFrame)
    }

    fn frame_mut(&mut self, frame_start: usize) -> Result<&mut [u8; 4096], TestStoreError> {
        self.frames
            .get_mut(&frame_start)
            .map(Box::as_mut)
            .ok_or(TestStoreError::MissingFrame)
    }

    fn range(offset: usize, len: usize) -> Result<core::ops::Range<usize>, TestStoreError> {
        let end = offset
            .checked_add(len)
            .ok_or(TestStoreError::RangeOutOfBounds)?;
        if end > 4096 {
            return Err(TestStoreError::RangeOutOfBounds);
        }
        Ok(offset..end)
    }
}

impl FrameStore for TestFrameStore {
    type Error = TestStoreError;

    fn zero_frame(&mut self, frame_start: usize) -> Result<(), Self::Error> {
        self.zeroes += 1;
        if self.fail_zero_frame == Some(self.zeroes) {
            return Err(TestStoreError::InjectedFailure);
        }
        self.frames.insert(frame_start, Box::new([0; 4096]));
        Ok(())
    }

    fn read_u64(&self, frame_start: usize, index: usize) -> Result<u64, Self::Error> {
        let reads = self.reads.get() + 1;
        self.reads.set(reads);
        if self.fail_read_u64 == Some(reads) {
            return Err(TestStoreError::InjectedFailure);
        }
        if index >= 512 {
            return Err(TestStoreError::IndexOutOfBounds);
        }
        let offset = index * 8;
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&self.frame(frame_start)?[offset..offset + 8]);
        Ok(u64::from_le_bytes(bytes))
    }

    fn write_u64(
        &mut self,
        frame_start: usize,
        index: usize,
        value: u64,
    ) -> Result<(), Self::Error> {
        if index >= 512 {
            return Err(TestStoreError::IndexOutOfBounds);
        }
        self.writes += 1;
        if self.fail_write == Some(self.writes) {
            return Err(TestStoreError::InjectedFailure);
        }
        let offset = index * 8;
        self.frame_mut(frame_start)?[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    fn copy_into(
        &mut self,
        frame_start: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), Self::Error> {
        let range = Self::range(offset, bytes.len())?;
        self.frame_mut(frame_start)?[range].copy_from_slice(bytes);
        Ok(())
    }

    fn copy_out(
        &self,
        frame_start: usize,
        offset: usize,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        let range = Self::range(offset, output.len())?;
        output.copy_from_slice(&self.frame(frame_start)?[range]);
        Ok(())
    }
}

fn test_allocator<const WORDS: usize>(base: usize, end: usize) -> FrameAllocator<WORDS> {
    // Safety: each test owns its independent bitmap model and never dereferences these
    // synthetic physical addresses.
    unsafe { FrameAllocator::new(base, end) }.unwrap()
}

/// 実allocatorへ委譲しつつ、所有権を戻す返却（`deallocate_recoverable`）
/// だけを拒むframe供給元。拒否時は本物と同じくframeを呼び出し側へ返す。
struct RefusingSource<'a> {
    inner: &'a mut FrameAllocator<8>,
}

impl FrameSource for RefusingSource<'_> {
    fn allocate(&mut self) -> Option<PhysFrame> {
        self.inner.allocate()
    }

    fn allocate_at(&mut self, start: usize) -> Option<PhysFrame> {
        self.inner.allocate_at(start)
    }

    fn allocate_contiguous(&mut self, frames: &mut [Option<PhysFrame>]) -> bool {
        self.inner.allocate_contiguous(frames)
    }

    fn deallocate(&mut self, frame: PhysFrame) -> Result<(), FrameError> {
        self.inner.deallocate(frame)
    }

    fn deallocate_recoverable(&mut self, frame: PhysFrame) -> Result<(), (FrameError, PhysFrame)> {
        Err((FrameError::DoubleFree, frame))
    }

    fn allocator_id(&self) -> u64 {
        self.inner.allocator_id()
    }

    fn stats(&self) -> FrameStats {
        self.inner.stats()
    }
}

/// 確定済みのspaceに、user pageを1枚だけmapして返す。
fn space_with_one_user_page(
    allocator: &mut FrameAllocator<8>,
    store: &mut TestFrameStore,
) -> (super::AddressSpace, VirtPage, PhysAddr, PageFlags) {
    let mut space = AddressSpaceBuilder::new(allocator, store).unwrap().finish();
    let page = VirtPage::from_start(0x0010_0000).unwrap();
    let flags = PageFlags::new(true, true, false, true).unwrap();
    let mapped = space.map_new_zeroed(allocator, store, page, flags).unwrap();
    (space, page, mapped.physical(), flags)
}

#[test]
fn failed_mapping_returns_root_intermediate_and_leaf_frames() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();

    let error = {
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0010_0000).unwrap(),
                PageFlags::new(true, true, false, true).unwrap(),
            )
            .unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0010_0000).unwrap(),
                PageFlags::new(true, false, true, true).unwrap(),
            )
            .unwrap_err()
    };

    assert_eq!(error, VmError::AlreadyMapped);
    assert_eq!(allocator.stats(), before);
}

#[test]
fn translate_preserves_leaf_permissions() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();

    let user = VirtPage::from_start(0x0010_0000).unwrap();
    let flags = PageFlags::new(true, false, true, true).unwrap();
    let physical = builder.map_new_zeroed(user, flags).unwrap();
    let space = builder.finish();

    assert_eq!(
        space.translate(&store, user.start()).unwrap(),
        (physical.physical(), flags),
    );
    assert_eq!(
        space
            .translate(&store, VirtAddr::try_new(0x0010_0123).unwrap())
            .unwrap(),
        (PhysAddr::try_new(0x4123).unwrap(), flags),
    );
}

#[test]
fn borrowed_kernel_mapping_remains_supervisor_only() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    let page = VirtPage::from_start(0xffff_ffc0_0020_0000).unwrap();
    let physical = PhysAddr::try_new(0x8020_0000).unwrap();
    let flags = PageFlags::new(true, false, true, false).unwrap();

    builder.map_borrowed(page, physical, flags).unwrap();
    let space = builder.finish();

    assert_eq!(
        space.translate(&store, page.start()).unwrap(),
        (physical, flags)
    );
    assert!(!space.translate(&store, page.start()).unwrap().1.user());
}

// Catches clearing a user leaf or a non-identity leaf at the guard address,
// or leaving the identity kernel leaf reachable after the call.
#[test]
fn unmap_identity_clears_only_the_borrowed_identity_leaf() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    let kernel = VirtPage::from_start(0x8020_0000).unwrap();
    let neighbour = VirtPage::from_start(0x8020_1000).unwrap();
    let aliased = VirtPage::from_start(0x8020_2000).unwrap();
    let user = VirtPage::from_start(0x0010_0000).unwrap();
    let rw = PageFlags::supervisor_rw();
    for page in [kernel, neighbour] {
        let physical = PhysAddr::try_new(page.start().as_u64()).unwrap();
        builder.map_borrowed(page, physical, rw).unwrap();
    }
    builder
        .map_borrowed(aliased, PhysAddr::try_new(0x8030_0000).unwrap(), rw)
        .unwrap();
    builder
        .map_new_zeroed(user, PageFlags::new(true, true, false, true).unwrap())
        .unwrap();
    let mut space = builder.finish();
    let owned = space.owned_frames();

    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, kernel),
        Ok(true)
    );
    assert_eq!(
        space.translate(&store, kernel.start()),
        Err(VmError::NotMapped)
    );
    assert!(space.translate(&store, neighbour.start()).is_ok());
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, kernel),
        Ok(false)
    );
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, aliased),
        Ok(false)
    );
    assert!(space.translate(&store, aliased.start()).is_ok());
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, user),
        Ok(false)
    );
    assert!(space.translate(&store, user.start()).is_ok());
    assert_eq!(space.owned_frames(), owned);
}

// Catches megapage mappings translating to the wrong frame or a guard
// unmap clearing the whole 2 MiB: the block must translate with the
// in-block offset, and unmapping one page must split the block into an
// owned 4 KiB table that keeps every other page mapped and is reclaimed.
#[test]
fn megapage_translates_and_splits_when_one_page_is_unmapped() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    let base = VirtPage::from_start(0x8040_0000).unwrap();
    let rw = PageFlags::supervisor_rw();
    builder
        .map_borrowed_mega(base, PhysAddr::try_new(0x8040_0000).unwrap(), rw)
        .unwrap();
    assert_eq!(
        builder.map_borrowed(
            VirtPage::from_start(0x8040_1000).unwrap(),
            PhysAddr::try_new(0x8040_1000).unwrap(),
            rw
        ),
        Err(VmError::AlreadyMapped)
    );
    assert_eq!(
        builder.map_borrowed_mega(
            VirtPage::from_start(0x8060_1000).unwrap(),
            PhysAddr::try_new(0x8060_1000).unwrap(),
            rw
        ),
        Err(VmError::Address(crate::vm::AddressError::Unaligned))
    );
    let mut space = builder.finish();
    let owned = space.owned_frames();

    let inside = VirtAddr::try_new(0x8045_6789).unwrap();
    assert_eq!(
        space.translate(&store, inside),
        Ok((PhysAddr::try_new(0x8045_6789).unwrap(), rw))
    );

    let guard = VirtPage::from_start(0x8045_6000).unwrap();
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, guard),
        Ok(true)
    );
    assert_eq!(space.owned_frames(), owned + 1);
    assert_eq!(
        space.translate(&store, guard.start()),
        Err(VmError::NotMapped)
    );
    for address in [0x8040_0000, 0x8045_5fff, 0x8045_7000, 0x805f_f000] {
        let address = VirtAddr::try_new(address).unwrap();
        assert_eq!(
            space
                .translate(&store, address)
                .map(|(physical, _)| physical.as_u64()),
            Ok(address.as_u64())
        );
    }
    // 分割済みのtableからもう1 pageを外してもtableは増えない。
    let other = VirtPage::from_start(0x8050_0000).unwrap();
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, other),
        Ok(true)
    );
    assert_eq!(space.owned_frames(), owned + 1);
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches the ledger silently capping ownership at a fixed capacity:
// a space must keep recording frames as long as the heap keeps growing,
// well past the arena sizes the previous array storage allowed.
#[test]
fn storage_grows_beyond_the_old_fixed_capacity() {
    let mut allocator = test_allocator::<256>(0x1000, 0x101_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();

    // 1 GiB刻みの8領域へmapすると、領域ごとに中間table+leafが必要に
    // なり、所有frameは旧fixture容量(3)を大きく超える。
    for index in 0..8u64 {
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0010_0000 + index * 0x4000_0000).unwrap(),
                PageFlags::new(true, true, false, true).unwrap(),
            )
            .unwrap();
    }
    let space = builder.finish();

    assert!(space.owned_frames() > 3 * 8);
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats().allocated, 0);
}

#[test]
fn allocator_exhaustion_rolls_back_builder_frames() {
    let mut allocator = test_allocator::<1>(0x1000, 0x4000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();

    let error = {
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0030_0000).unwrap(),
                PageFlags::new(true, true, false, true).unwrap(),
            )
            .unwrap_err()
    };

    assert_eq!(error, VmError::OutOfFrames);
    assert_eq!(allocator.stats(), before);
}

#[test]
fn zero_frame_failure_while_allocating_an_intermediate_table_returns_everything_for_reuse() {
    // Catches a rollback mutation that leaves the root table recorded after child zeroing fails.
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::fail_on_zero_frame(2);

    let error = {
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0040_0000).unwrap(),
                PageFlags::new(true, false, true, true).unwrap(),
            )
            .unwrap_err()
    };

    assert_eq!(error, VmError::Store(TestStoreError::InjectedFailure));
    assert_eq!(allocator.stats(), before);
    let retry = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    assert_eq!(retry.root().as_u64(), 0x1000);
    drop(retry);
}

#[test]
fn read_u64_failure_before_the_page_walk_returns_the_root_for_reuse() {
    // Catches a mutation that bypasses builder-drop rollback after the first PTE read fails.
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::fail_on_read_u64(1);

    let error = {
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0040_0000).unwrap(),
                PageFlags::new(true, false, true, true).unwrap(),
            )
            .unwrap_err()
    };

    assert_eq!(error, VmError::Store(TestStoreError::InjectedFailure));
    assert_eq!(allocator.stats(), before);
    let retry = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    assert_eq!(retry.root().as_u64(), 0x1000);
    drop(retry);
}

#[test]
fn leaf_pte_write_failure_returns_every_owned_frame_for_reuse() {
    // Catches a mutation that leaks the leaf frame when its final PTE installation fails.
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::fail_on_write(3);

    let error = {
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(0x0040_0000).unwrap(),
                PageFlags::new(true, false, true, true).unwrap(),
            )
            .unwrap_err()
    };

    assert_eq!(error, VmError::Store(TestStoreError::InjectedFailure));
    assert_eq!(allocator.stats(), before);
    let retry = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    assert_eq!(retry.root().as_u64(), 0x1000);
    drop(retry);
}

#[test]
fn translate_reports_an_unmapped_page() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let mut store = TestFrameStore::default();
    let builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    let space = builder.finish();

    assert_eq!(
        space.translate(&store, VirtAddr::try_new(0x0080_0000).unwrap()),
        Err(VmError::NotMapped)
    );
}

#[test]
fn destroy_returns_owned_frames_but_not_borrowed_frames() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    builder
        .map_borrowed(
            VirtPage::from_start(0xffff_ffc0_0040_0000).unwrap(),
            PhysAddr::try_new(0x8020_0000).unwrap(),
            PageFlags::new(true, false, true, false).unwrap(),
        )
        .unwrap();
    let space = builder.finish();

    assert_eq!(allocator.stats().allocated, 3);
    space.destroy(&mut allocator).unwrap();

    assert_eq!(allocator.stats(), before);
}

#[test]
fn destroyed_storage_can_build_a_new_address_space() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let mut store = TestFrameStore::default();

    {
        let mut first = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        first
            .map_new_zeroed(
                VirtPage::from_start(0x0010_0000).unwrap(),
                PageFlags::new(true, true, false, true).unwrap(),
            )
            .unwrap();
        first.finish().destroy(&mut allocator).unwrap();
    }

    let second = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    assert_eq!(second.root().as_u64(), 0x1000);
    drop(second);
}

#[test]
fn test_frame_store_checks_word_and_byte_ranges() {
    let mut store = TestFrameStore::default();
    store.zero_frame(0x1000).unwrap();
    let mut output = Vec::from([0_u8; 2]);

    assert_eq!(
        store.read_u64(0x1000, 512),
        Err(TestStoreError::IndexOutOfBounds)
    );
    assert_eq!(
        store.write_u64(0x1000, 512, 0),
        Err(TestStoreError::IndexOutOfBounds)
    );
    assert_eq!(
        store.copy_into(0x1000, 4095, &[1, 2]),
        Err(TestStoreError::RangeOutOfBounds)
    );
    assert_eq!(
        store.copy_out(0x1000, usize::MAX, &mut output),
        Err(TestStoreError::RangeOutOfBounds)
    );
}

#[test]
fn mapped_user_page_uses_four_owned_frames() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    let mapped = builder
        .map_new_zeroed(
            VirtPage::from_start(0x0010_0000).unwrap(),
            PageFlags::new(true, true, false, true).unwrap(),
        )
        .unwrap();
    let space = builder.finish();

    assert_eq!(mapped.physical().as_u64(), 0x4000);
    assert_eq!(
        allocator.stats(),
        FrameStats {
            total: 32,
            allocated: 4,
            free: 28,
        }
    );
    space.destroy(&mut allocator).unwrap();
}

#[test]
fn wrong_allocator_destroy_returns_the_space_for_retry() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    builder
        .map_new_zeroed(
            VirtPage::from_start(0x0010_0000).unwrap(),
            PageFlags::new(true, true, false, true).unwrap(),
        )
        .unwrap();
    let space = builder.finish();
    let mut other = test_allocator::<1>(0x41_000, 0x42_000);

    let failure = space.destroy(&mut other).unwrap_err();
    assert_eq!(failure.frame_error(), FrameError::WrongAllocator);
    assert_eq!(allocator.stats().allocated, 4);
    assert_eq!(other.stats().allocated, 0);

    let (error, space) = failure.into_parts();
    assert_eq!(error, FrameError::WrongAllocator);
    assert_eq!(
        space
            .translate(&store, VirtAddr::try_new(0x0010_0123).unwrap())
            .unwrap()
            .0
            .as_u64(),
        0x4123
    );
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);

    let retry = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    assert_eq!(retry.root().as_u64(), 0x1000);
    drop(retry);
}

// Catches post-finish growth that skips the ownership ledger or maps
// the wrong frame: the new page must translate with its flags and be
// returned by destroy along with its new intermediate tables.
#[test]
fn finished_space_maps_a_new_zeroed_page_and_owns_it() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let mut space = AddressSpaceBuilder::new(&mut allocator, &mut store)
        .unwrap()
        .finish();
    let page = VirtPage::from_start(0x0020_0000).unwrap();
    let flags = PageFlags::new(true, true, false, true).unwrap();

    let mapped = space
        .map_new_zeroed(&mut allocator, &mut store, page, flags)
        .unwrap();

    assert_eq!(
        space.translate(&store, page.start()).unwrap(),
        (mapped.physical(), flags)
    );
    assert_eq!(space.owned_frames(), 4);
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches growth that silently replaces an existing leaf.
#[test]
fn finished_space_rejects_mapping_an_already_mapped_page() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let mut store = TestFrameStore::default();
    let page = VirtPage::from_start(0x0010_0000).unwrap();
    let flags = PageFlags::new(true, true, false, true).unwrap();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    builder.map_new_zeroed(page, flags).unwrap();
    let mut space = builder.finish();
    let stats = allocator.stats();

    assert_eq!(
        space.map_new_zeroed(&mut allocator, &mut store, page, flags),
        Err(VmError::AlreadyMapped)
    );
    assert_eq!(allocator.stats(), stats);
    assert_eq!(space.owned_frames(), 4);
    space.destroy(&mut allocator).unwrap();
}

// Catches a failed growth leaking the intermediate tables it allocated
// or leaving a branch PTE that points at a freed frame.
#[test]
fn finished_space_growth_rolls_back_intermediate_tables_on_exhaustion() {
    // root + L1 tableの2 frameだけ。leafの確保で尽きる。
    let mut allocator = test_allocator::<1>(0x1000, 0x3000);
    let mut store = TestFrameStore::default();
    let mut space = AddressSpaceBuilder::new(&mut allocator, &mut store)
        .unwrap()
        .finish();
    let stats = allocator.stats();
    let page = VirtPage::from_start(0x0030_0000).unwrap();
    let flags = PageFlags::new(true, true, false, true).unwrap();

    assert_eq!(
        space.map_new_zeroed(&mut allocator, &mut store, page, flags),
        Err(VmError::OutOfFrames)
    );
    assert_eq!(allocator.stats(), stats);
    assert_eq!(space.owned_frames(), 1);
    assert_eq!(
        space.translate(&store, page.start()),
        Err(VmError::NotMapped)
    );
    space.destroy(&mut allocator).unwrap();
}

#[test]
fn same_range_allocator_instance_cannot_destroy_the_space() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let space = AddressSpaceBuilder::new(&mut allocator, &mut store)
        .unwrap()
        .finish();
    let mut same_range = test_allocator::<8>(0x1000, 0x21_000);

    let failure = space.destroy(&mut same_range).unwrap_err();
    assert_eq!(failure.frame_error(), FrameError::WrongAllocator);
    assert_eq!(allocator.stats().allocated, 1);
    assert_eq!(same_range.stats().allocated, 0);

    let (_, space) = failure.into_parts();
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches is_empty disagreeing with the ledger: a new ledger is empty,
// and a finished space's ledger holds at least its root table.
#[test]
fn storage_reports_empty_only_without_frames() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let mut store = TestFrameStore::default();
    assert!(super::AddressSpaceStorage::new().is_empty());

    let space = AddressSpaceBuilder::new(&mut allocator, &mut store)
        .unwrap()
        .finish();
    assert!(!space.storage.is_empty());
    assert_eq!(space.storage.len(), space.owned_frames());
    space.destroy(&mut allocator).unwrap();
}

// Catches the megapage alignment check accepting a pair where only one
// side is aligned: the virtual page and the physical frame must both sit
// on a 2 MiB boundary.
#[test]
fn megapage_mapping_requires_both_addresses_aligned() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let mut store = TestFrameStore::default();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    for (virt, phys) in [(0x8040_0000, 0x8041_0000), (0x8041_0000, 0x8040_0000)] {
        assert_eq!(
            builder.map_borrowed_mega(
                VirtPage::from_start(virt).unwrap(),
                PhysAddr::try_new(phys).unwrap(),
                PageFlags::supervisor_rw()
            ),
            Err(VmError::Address(crate::vm::AddressError::Unaligned)),
            "{virt:#x} -> {phys:#x}"
        );
    }
}

// Catches a failed PTE write leaving its fresh frame on the ledger until
// the builder drops: the frame must leave the ledger at once, so a
// builder that carries on owns only the tables it linked.
#[test]
fn failed_pte_writes_drop_their_frame_from_the_ledger_at_once() {
    let page = VirtPage::from_start(0x0010_0000).unwrap();
    let flags = PageFlags::new(true, true, false, true).unwrap();
    // 1回目のwriteはrootへのbranch、3回目はleafのPTEである。
    for (failing_write, owned) in [(1, 1), (3, 3)] {
        let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
        let before = allocator.stats();
        let mut store = TestFrameStore::fail_on_write(failing_write);
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
        assert_eq!(
            builder.map_new_zeroed(page, flags),
            Err(VmError::Store(TestStoreError::InjectedFailure))
        );

        let space = builder.finish();
        assert_eq!(space.owned_frames(), owned, "write {failing_write}");
        space.destroy(&mut allocator).unwrap();
        assert_eq!(allocator.stats(), before);
    }
}

// Catches a failed megapage split keeping its half-built table: when the
// branch that replaces the megapage cannot be written, the table leaves
// the ledger, its frame returns to the allocator, and the megapage still
// maps the page.
#[test]
fn failed_megapage_split_returns_its_table_and_keeps_the_megapage() {
    let mut allocator = test_allocator::<16>(0x1000, 0x41_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let rw = PageFlags::supervisor_rw();
    let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut store).unwrap();
    builder
        .map_borrowed_mega(
            VirtPage::from_start(0x8040_0000).unwrap(),
            PhysAddr::try_new(0x8040_0000).unwrap(),
            rw,
        )
        .unwrap();
    let mut space = builder.finish();
    let owned = space.owned_frames();
    let allocated = allocator.stats().allocated;

    // 新しいtableへleafを512個書いた後、megapageを差し替えるbranchで失敗させる。
    store.fail_write = Some(store.writes + 513);
    let guard = VirtPage::from_start(0x8045_6000).unwrap();
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, guard),
        Err(VmError::Store(TestStoreError::InjectedFailure))
    );
    assert_eq!(space.owned_frames(), owned);
    assert_eq!(allocator.stats().allocated, allocated);
    assert_eq!(
        space.translate(&store, guard.start()),
        Ok((PhysAddr::try_new(0x8045_6000).unwrap(), rw))
    );

    // 失敗が止めば同じpageを外せる。
    store.fail_write = None;
    assert_eq!(
        space.unmap_identity(&mut allocator, &mut store, guard),
        Ok(true)
    );
    assert_eq!(space.owned_frames(), owned + 1);
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches a failed PTE clear dropping the frame from the ledger: the page
// stays mapped, so the space must still own its frame.
#[test]
fn failed_user_unmap_write_keeps_the_page_and_its_frame() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let (mut space, page, physical, flags) = space_with_one_user_page(&mut allocator, &mut store);
    let owned = space.owned_frames();

    store.fail_write = Some(store.writes + 1);
    assert_eq!(
        space.unmap_owned_user(&mut allocator, &mut store, page),
        Err(VmError::Store(TestStoreError::InjectedFailure))
    );
    assert_eq!(space.owned_frames(), owned);
    assert_eq!(space.translate(&store, page.start()), Ok((physical, flags)));

    // 失敗が止めば同じpageを外せ、frameはallocatorへ戻る。
    store.fail_write = None;
    assert_eq!(
        space.unmap_owned_user(&mut allocator, &mut store, page),
        Ok(true)
    );
    assert_eq!(space.owned_frames(), owned - 1);
    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches a refused frame return leaving the page unmapped or the frame
// off the ledger: unmap_owned_user must write the PTE back and keep
// owning the frame it could not return.
#[test]
fn refused_user_frame_return_restores_the_mapping() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let (mut space, page, physical, flags) = space_with_one_user_page(&mut allocator, &mut store);
    let owned = space.owned_frames();

    let mut refusing = RefusingSource {
        inner: &mut allocator,
    };
    assert_eq!(
        space.unmap_owned_user(&mut refusing, &mut store, page),
        Err(VmError::OutOfFrames)
    );
    assert_eq!(space.owned_frames(), owned);
    assert_eq!(space.translate(&store, page.start()), Ok((physical, flags)));

    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}

// Catches destroy losing a frame the allocator refused: the space handed
// back must still own it, so a retry returns every frame, and the error's
// Debug output names the refusal.
#[test]
fn refused_destroy_keeps_the_refused_frame_for_retry() {
    let mut allocator = test_allocator::<8>(0x1000, 0x21_000);
    let before = allocator.stats();
    let mut store = TestFrameStore::default();
    let (space, _, _, _) = space_with_one_user_page(&mut allocator, &mut store);
    let owned = space.owned_frames();

    let failure = space
        .destroy(&mut RefusingSource {
            inner: &mut allocator,
        })
        .unwrap_err();
    assert_eq!(
        std::format!("{failure:?}"),
        "DestroyError { frame_error: DoubleFree, .. }"
    );
    let (error, space) = failure.into_parts();
    assert_eq!(error, FrameError::DoubleFree);
    assert_eq!(space.owned_frames(), owned);

    space.destroy(&mut allocator).unwrap();
    assert_eq!(allocator.stats(), before);
}
