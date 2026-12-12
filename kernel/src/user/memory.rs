//! pageごとの検証付きuser memory copy。

use crate::{
    memory::frame::PAGE_SIZE,
    vm::{AddressSpace, FrameStore, VirtAddr, VmError},
};

/// 検証付きcopyが拒絶した理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserMemoryError<E> {
    /// 対象pageがuser address spaceに存在しない。
    Unmapped,
    /// 対象pageがU=1かつ読み取り可能ではない。
    Permission,
    /// `start + len`がアドレス空間を超えて表現できない。
    AddressOverflow,
    /// kernel側frame storeの読み出しが失敗した。
    Store(E),
}

/// user仮想range全体が`U`かつ書き込み可能か、copyの前に検証する。
///
/// `read`はstdinの消費が不可逆なため、sourceへ触れる前に呼び出し側が
/// この検査でEFAULTを確定させる。page walkの順序とerrorの優先順位は
/// `copy_from_user`と同じである。
pub fn check_user_writable_range<M: FrameStore>(
    space: &AddressSpace,
    memory: &M,
    start: u64,
    len: usize,
) -> Result<(), UserMemoryError<M::Error>> {
    let length = u64::try_from(len).map_err(|_| UserMemoryError::AddressOverflow)?;
    start
        .checked_add(length)
        .ok_or(UserMemoryError::AddressOverflow)?;
    let mut checked = 0usize;
    while checked < len {
        let address = start + checked as u64;
        let page_offset = address as usize % PAGE_SIZE;
        let chunk = core::cmp::min(PAGE_SIZE - page_offset, len - checked);
        let virtual_address = VirtAddr::try_new(address).map_err(|_| UserMemoryError::Unmapped)?;
        let (_, flags) = space
            .translate(memory, virtual_address)
            .map_err(|error| match error {
                VmError::Store(store) => UserMemoryError::Store(store),
                _ => UserMemoryError::Unmapped,
            })?;
        if !flags.user() || !flags.write() {
            return Err(UserMemoryError::Permission);
        }
        checked += chunk;
    }
    Ok(())
}

/// user仮想rangeの先頭`output.len()`byteを、pageごとの検証を通して
/// kernel bufferへcopyする。
///
/// `start.checked_add(len)`でrangeを先に確定させ、各pageについて`U`と`R`を
/// 確認してから、そのpage内のbyteだけ`FrameStore::copy_out`する。呼び出し側が
/// 用意するbufferは4,096 byte以下でなければならず、user pointerがRustの
/// 参照やraw pointerとして解されることは決してない。
pub fn copy_from_user<M: FrameStore>(
    space: &AddressSpace,
    memory: &M,
    start: u64,
    output: &mut [u8],
) -> Result<(), UserMemoryError<M::Error>> {
    let length = u64::try_from(output.len()).map_err(|_| UserMemoryError::AddressOverflow)?;
    // rangeを先に確定させ、以降のpage walkがこの中に収まるようにする。
    start
        .checked_add(length)
        .ok_or(UserMemoryError::AddressOverflow)?;
    let mut copied = 0usize;
    while copied < output.len() {
        let address = start + copied as u64;
        let page_offset = address as usize % PAGE_SIZE;
        let chunk = core::cmp::min(PAGE_SIZE - page_offset, output.len() - copied);
        let virtual_address = VirtAddr::try_new(address).map_err(|_| UserMemoryError::Unmapped)?;
        let (physical, flags) =
            space
                .translate(memory, virtual_address)
                .map_err(|error| match error {
                    VmError::Store(store) => UserMemoryError::Store(store),
                    _ => UserMemoryError::Unmapped,
                })?;
        if !flags.user() || !flags.read() {
            return Err(UserMemoryError::Permission);
        }
        let frame_start = (physical.as_u64() - page_offset as u64) as usize;
        memory
            .copy_out(
                frame_start,
                page_offset,
                &mut output[copied..copied + chunk],
            )
            .map_err(UserMemoryError::Store)?;
        copied += chunk;
    }
    Ok(())
}

/// kernel bufferの先頭`bytes.len()`byteを、pageごとの検証を通して
/// user仮想rangeへcopyする。
///
/// `copy_from_user`と同じwalk順で各pageの`U`と`W`を確認してから、その
/// page内のbyteだけ`FrameStore::copy_into`する。user pointerがRustの
/// 参照やraw pointerとして解されることは決してない。
/// syscall側では、副作用の前に`EFAULT`を確定させる必要がある場合は
/// 先に`check_user_writable_range`を呼び、実際のcopyをこの関数へ任せる。
/// copyが検査と同じpage walkを通るため、検査経路と書き込み経路が
/// ずれて見逃すことがない。
pub fn copy_to_user<M: FrameStore>(
    space: &AddressSpace,
    memory: &mut M,
    start: u64,
    bytes: &[u8],
) -> Result<(), UserMemoryError<M::Error>> {
    let length = u64::try_from(bytes.len()).map_err(|_| UserMemoryError::AddressOverflow)?;
    // rangeを先に確定させ、以降のpage walkがこの中に収まるようにする。
    start
        .checked_add(length)
        .ok_or(UserMemoryError::AddressOverflow)?;
    let mut copied = 0usize;
    while copied < bytes.len() {
        let address = start + copied as u64;
        let page_offset = address as usize % PAGE_SIZE;
        let chunk = core::cmp::min(PAGE_SIZE - page_offset, bytes.len() - copied);
        let virtual_address = VirtAddr::try_new(address).map_err(|_| UserMemoryError::Unmapped)?;
        let (physical, flags) =
            space
                .translate(memory, virtual_address)
                .map_err(|error| match error {
                    VmError::Store(store) => UserMemoryError::Store(store),
                    _ => UserMemoryError::Unmapped,
                })?;
        if !flags.user() || !flags.write() {
            return Err(UserMemoryError::Permission);
        }
        let frame_start = (physical.as_u64() - page_offset as u64) as usize;
        memory
            .copy_into(frame_start, page_offset, &bytes[copied..copied + chunk])
            .map_err(UserMemoryError::Store)?;
        copied += chunk;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

    use super::{UserMemoryError, check_user_writable_range, copy_from_user, copy_to_user};
    use crate::{
        memory::frame::{FrameAllocator, PAGE_SIZE},
        vm::{
            AddressSpace, AddressSpaceBuilder, FrameStore, PageFlags, PhysAddr, VirtAddr, VirtPage,
        },
    };

    const FIRST_USER_PAGE: u64 = 0x0010_0000;
    // 最初のuser pageの上端であり、同時に次のuser pageの下端でもある。
    const USER_PAGE_END: u64 = 0x0010_1000;
    const SUPERVISOR_PAGE: u64 = 0x8020_0000;
    const UNMAPPED_PAGE: u64 = 0x0030_0000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TestStoreError {
        MissingFrame,
        RangeOutOfBounds,
    }

    #[derive(Default)]
    struct TestFrameStore {
        frames: BTreeMap<usize, Box<[u8; PAGE_SIZE]>>,
    }

    impl TestFrameStore {
        fn frame(&self, frame_start: usize) -> Result<&[u8; PAGE_SIZE], TestStoreError> {
            self.frames
                .get(&frame_start)
                .map(Box::as_ref)
                .ok_or(TestStoreError::MissingFrame)
        }

        fn frame_mut(
            &mut self,
            frame_start: usize,
        ) -> Result<&mut [u8; PAGE_SIZE], TestStoreError> {
            self.frames
                .get_mut(&frame_start)
                .map(Box::as_mut)
                .ok_or(TestStoreError::MissingFrame)
        }

        fn range(offset: usize, len: usize) -> Result<core::ops::Range<usize>, TestStoreError> {
            let end = offset
                .checked_add(len)
                .ok_or(TestStoreError::RangeOutOfBounds)?;
            if end > PAGE_SIZE {
                return Err(TestStoreError::RangeOutOfBounds);
            }
            Ok(offset..end)
        }
    }

    impl FrameStore for TestFrameStore {
        type Error = TestStoreError;

        fn zero_frame(&mut self, frame_start: usize) -> Result<(), Self::Error> {
            self.frames.insert(frame_start, Box::new([0; PAGE_SIZE]));
            Ok(())
        }

        fn read_u64(&self, frame_start: usize, index: usize) -> Result<u64, Self::Error> {
            if index >= PAGE_SIZE / 8 {
                return Err(TestStoreError::RangeOutOfBounds);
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
            if index >= PAGE_SIZE / 8 {
                return Err(TestStoreError::RangeOutOfBounds);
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

    // 2枚の読めるuser page ('a','b'を1枚目の末尾、'c','d'を2枚目の先頭へ)、
    // U=0のborrowed supervisor pageを持ち、それ以外は未mapの空間を返す。
    fn copy_fixture(start: u64, len: usize) -> Result<Vec<u8>, UserMemoryError<TestStoreError>> {
        let mut allocator = unsafe { FrameAllocator::<16>::new(0x1000, 0x41_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        let user_flags = PageFlags::new(true, true, false, true).unwrap();
        let first = builder
            .map_new_zeroed(VirtPage::from_start(FIRST_USER_PAGE).unwrap(), user_flags)
            .unwrap();
        builder
            .copy_into(first, (USER_PAGE_END - FIRST_USER_PAGE) as usize - 2, b"ab")
            .unwrap();
        let second = builder
            .map_new_zeroed(VirtPage::from_start(USER_PAGE_END).unwrap(), user_flags)
            .unwrap();
        builder.copy_into(second, 0, b"cd").unwrap();
        builder
            .map_borrowed(
                VirtPage::from_start(SUPERVISOR_PAGE).unwrap(),
                PhysAddr::try_new(SUPERVISOR_PAGE).unwrap(),
                PageFlags::supervisor_r(),
            )
            .unwrap();
        let space = builder.finish();

        let mut output = vec![0u8; len];
        copy_from_user(&space, &memory, start, &mut output).map(|()| output)
    }

    // Catches granting copy access to supervisor pages or unmapped pages.
    #[test]
    fn copy_rejects_supervisor_and_unmapped_pages() {
        assert_eq!(
            copy_fixture(SUPERVISOR_PAGE, 1),
            Err(UserMemoryError::Permission)
        );
        assert_eq!(
            copy_fixture(UNMAPPED_PAGE, 1),
            Err(UserMemoryError::Unmapped)
        );
    }

    // Catches overreading past the requested length, copying only part of a
    // page-crossing range, or failing the second page walk.
    #[test]
    fn copy_crosses_two_readable_user_pages_without_overread() {
        assert_eq!(
            copy_fixture(USER_PAGE_END - 2, 4),
            Ok(vec![b'a', b'b', b'c', b'd'])
        );
    }

    // Catches treating an execute-only user page as readable.
    #[test]
    fn copy_rejects_user_pages_without_read_permission() {
        let mut allocator = unsafe { FrameAllocator::<8>::new(0x1000, 0x21_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(FIRST_USER_PAGE).unwrap(),
                PageFlags::new(false, false, true, true).unwrap(),
            )
            .unwrap();
        let space = builder.finish();

        let mut output = [0u8; 1];
        assert_eq!(
            copy_from_user(&space, &memory, FIRST_USER_PAGE, &mut output),
            Err(UserMemoryError::Permission)
        );
    }

    // Catches wrapping the end address instead of rejecting the range.
    #[test]
    fn copy_rejects_ranges_that_overflow_the_address_space() {
        assert_eq!(
            copy_fixture(u64::MAX - 1, 4),
            Err(UserMemoryError::AddressOverflow)
        );
    }

    // copy_fixtureと同じ空間配置で、書き込み検証だけを実行する。
    fn check_fixture(start: u64, len: usize) -> Result<(), UserMemoryError<TestStoreError>> {
        let mut allocator = unsafe { FrameAllocator::<16>::new(0x1000, 0x41_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        let user_flags = PageFlags::new(true, true, false, true).unwrap();
        builder
            .map_new_zeroed(VirtPage::from_start(FIRST_USER_PAGE).unwrap(), user_flags)
            .unwrap();
        builder
            .map_new_zeroed(VirtPage::from_start(USER_PAGE_END).unwrap(), user_flags)
            .unwrap();
        builder
            .map_borrowed(
                VirtPage::from_start(SUPERVISOR_PAGE).unwrap(),
                PhysAddr::try_new(SUPERVISOR_PAGE).unwrap(),
                PageFlags::supervisor_r(),
            )
            .unwrap();
        let space = builder.finish();

        check_user_writable_range(&space, &memory, start, len)
    }

    // Catches rejecting a writable range or stopping at the first page.
    #[test]
    fn writable_check_accepts_writable_ranges_across_pages() {
        assert_eq!(check_fixture(FIRST_USER_PAGE, 1), Ok(()));
        assert_eq!(check_fixture(USER_PAGE_END - 2, 4), Ok(()));
        assert_eq!(check_fixture(USER_PAGE_END, 0), Ok(()));
    }

    // Catches granting write access to supervisor, unmapped, or read-only pages.
    #[test]
    fn writable_check_rejects_unwritable_pages() {
        assert_eq!(
            check_fixture(SUPERVISOR_PAGE, 1),
            Err(UserMemoryError::Permission)
        );
        assert_eq!(
            check_fixture(UNMAPPED_PAGE, 1),
            Err(UserMemoryError::Unmapped)
        );

        let mut allocator = unsafe { FrameAllocator::<8>::new(0x1000, 0x21_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(FIRST_USER_PAGE).unwrap(),
                PageFlags::new(true, false, false, true).unwrap(),
            )
            .unwrap();
        let space = builder.finish();

        assert_eq!(
            check_user_writable_range(&space, &memory, FIRST_USER_PAGE, 1),
            Err(UserMemoryError::Permission)
        );
    }

    // Catches wrapping the end address instead of rejecting the range.
    #[test]
    fn writable_check_rejects_ranges_that_overflow_the_address_space() {
        assert_eq!(
            check_fixture(u64::MAX - 1, 4),
            Err(UserMemoryError::AddressOverflow)
        );
    }

    // copy_fixtureと同じ空間配置で、user rangeへの書き込みを実行して
    // 結果をstoreから読み戻す。空きpageは全てゼロ初期化済みである。
    fn write_fixture(start: u64, bytes: &[u8]) -> Result<Vec<u8>, UserMemoryError<TestStoreError>> {
        let mut allocator = unsafe { FrameAllocator::<16>::new(0x1000, 0x41_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        let user_flags = PageFlags::new(true, true, false, true).unwrap();
        builder
            .map_new_zeroed(VirtPage::from_start(FIRST_USER_PAGE).unwrap(), user_flags)
            .unwrap();
        builder
            .map_new_zeroed(VirtPage::from_start(USER_PAGE_END).unwrap(), user_flags)
            .unwrap();
        builder
            .map_borrowed(
                VirtPage::from_start(SUPERVISOR_PAGE).unwrap(),
                PhysAddr::try_new(SUPERVISOR_PAGE).unwrap(),
                PageFlags::supervisor_r(),
            )
            .unwrap();
        let space = builder.finish();

        copy_to_user(&space, &mut memory, start, bytes)?;
        let mut output = vec![0u8; bytes.len()];
        copy_from_user(&space, &memory, start, &mut output).map(|()| output)
    }

    // Catches a page-crossing write stopping at the first page or landing
    // at the wrong offset.
    #[test]
    fn copy_to_user_writes_across_two_writable_user_pages() {
        assert_eq!(
            write_fixture(USER_PAGE_END - 2, b"wxyz"),
            Ok(b"wxyz".to_vec())
        );
    }

    // Catches granting write access to supervisor or unmapped pages.
    #[test]
    fn copy_to_user_rejects_supervisor_and_unmapped_pages() {
        assert_eq!(
            write_fixture(SUPERVISOR_PAGE, b"x"),
            Err(UserMemoryError::Permission)
        );
        assert_eq!(
            write_fixture(UNMAPPED_PAGE, b"x"),
            Err(UserMemoryError::Unmapped)
        );
    }

    // Catches treating a read-only user page as writable.
    #[test]
    fn copy_to_user_rejects_user_pages_without_write_permission() {
        let mut allocator = unsafe { FrameAllocator::<8>::new(0x1000, 0x21_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(FIRST_USER_PAGE).unwrap(),
                PageFlags::new(true, false, false, true).unwrap(),
            )
            .unwrap();
        let space = builder.finish();

        assert_eq!(
            copy_to_user(&space, &mut memory, FIRST_USER_PAGE, b"x"),
            Err(UserMemoryError::Permission)
        );
    }

    // Catches wrapping the end address instead of rejecting the range.
    #[test]
    fn copy_to_user_rejects_ranges_that_overflow_the_address_space() {
        assert_eq!(
            write_fixture(u64::MAX - 1, b"wxyz"),
            Err(UserMemoryError::AddressOverflow)
        );
    }

    // Catches a page walk that re-checks the first page instead of moving on,
    // so a range that runs off the last mapped page passes.
    #[test]
    fn ranges_that_run_off_the_mapped_pages_are_rejected() {
        // 2枚目のuser pageの末尾2 byteから始まり、未mapの次pageへ2 byteはみ出す。
        let tail = USER_PAGE_END + PAGE_SIZE as u64 - 2;
        assert_eq!(check_fixture(tail, 4), Err(UserMemoryError::Unmapped));
        assert_eq!(copy_fixture(tail, 4), Err(UserMemoryError::Unmapped));
        assert_eq!(write_fixture(tail, b"wxyz"), Err(UserMemoryError::Unmapped));
    }

    // 1枚のuser RW pageだけを持つ空間と、そのpage tableとframeを持つstoreを返す。
    // storeからframeを抜き、読み書きの失敗を起こすために使う。
    fn one_page_space() -> (AddressSpace, TestFrameStore) {
        let mut allocator = unsafe { FrameAllocator::<8>::new(0x1000, 0x21_000) }.unwrap();
        let mut memory = TestFrameStore::default();
        let mut builder = AddressSpaceBuilder::new(&mut allocator, &mut memory).unwrap();
        builder
            .map_new_zeroed(
                VirtPage::from_start(FIRST_USER_PAGE).unwrap(),
                PageFlags::new(true, true, false, true).unwrap(),
            )
            .unwrap();
        let space = builder.finish();
        (space, memory)
    }

    // Catches reporting a frame store that fails during the page walk as an
    // unmapped page, which would hide a kernel fault behind EFAULT.
    #[test]
    fn page_table_read_failures_are_store_errors() {
        let (space, mut memory) = one_page_space();
        // root page tableも消えるため、page walkの最初の読み出しで失敗する。
        memory.frames.clear();
        let missing = Err(UserMemoryError::Store(TestStoreError::MissingFrame));

        assert_eq!(
            check_user_writable_range(&space, &memory, FIRST_USER_PAGE, 1),
            missing
        );
        let mut output = [0u8; 1];
        assert_eq!(
            copy_from_user(&space, &memory, FIRST_USER_PAGE, &mut output),
            missing
        );
        assert_eq!(
            copy_to_user(&space, &mut memory, FIRST_USER_PAGE, b"x"),
            missing
        );
    }

    // Catches losing frame store errors from the data copy itself, and a
    // writable check that touches page contents instead of only the tables.
    #[test]
    fn data_frame_failures_are_store_errors_for_copies_only() {
        let (space, mut memory) = one_page_space();
        let (physical, _) = space
            .translate(&memory, VirtAddr::try_new(FIRST_USER_PAGE).unwrap())
            .unwrap();
        // page tableは残し、user pageのframeだけを消す。
        memory.frames.remove(&(physical.as_u64() as usize));
        let missing = Err(UserMemoryError::Store(TestStoreError::MissingFrame));

        assert_eq!(
            check_user_writable_range(&space, &memory, FIRST_USER_PAGE, 1),
            Ok(())
        );
        let mut output = [0u8; 1];
        assert_eq!(
            copy_from_user(&space, &memory, FIRST_USER_PAGE, &mut output),
            missing
        );
        assert_eq!(
            copy_to_user(&space, &mut memory, FIRST_USER_PAGE, b"x"),
            missing
        );
    }
}
