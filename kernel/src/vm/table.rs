use alloc::vec::Vec;
use core::fmt;

use crate::{
    memory::frame::{FrameError, FrameSource, PhysFrame},
    vm::{
        AddressError, FrameStore, PageFlags, PageTableEntry, PhysAddr, PhysPageNum, PteError,
        VirtAddr, VirtPage,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    PageTable,
    User,
    Stack,
}

#[derive(Debug, PartialEq, Eq)]
pub struct OwnedFrame {
    frame: PhysFrame,
    kind: FrameKind,
}

/// 1つのaddress spaceが所有するframeのLIFO台帳。heap上の`Vec`で持ち、
/// 件数はframe poolとheap成長が許す限り可変である。
/// `destroy`/rollback経路がpop順にframeを返す。
pub struct AddressSpaceStorage {
    frames: Vec<OwnedFrame>,
}

impl AddressSpaceStorage {
    pub const fn new() -> Self {
        Self { frames: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// 台帳への追記はheap割り当てを伴うため失敗しうる。失敗時はframeを
    /// 呼び出し側へ返し、callerがallocatorへ解放する。
    fn push<E>(
        &mut self,
        frame: PhysFrame,
        kind: FrameKind,
    ) -> Result<(), (VmError<E>, PhysFrame)> {
        if self.frames.try_reserve(1).is_err() {
            return Err((VmError::CapacityExceeded, frame));
        }
        self.frames.push(OwnedFrame { frame, kind });
        Ok(())
    }

    fn pop(&mut self) -> Option<OwnedFrame> {
        self.frames.pop()
    }

    /// pop直後の再格納専用。popがcapacityを残すため失敗しない。
    fn restore_last(&mut self, owned: OwnedFrame) {
        self.frames.push(owned);
    }

    /// `start`から始まる`kind`のframeを台帳から取り出す。台帳は`destroy`が
    /// 全件を返すだけなので、途中の要素を抜いても順序の約束は崩れない。
    fn take(&mut self, start: usize, kind: FrameKind) -> Option<OwnedFrame> {
        let index = self
            .frames
            .iter()
            .position(|owned| owned.frame.start() == start && owned.kind == kind)?;
        Some(self.frames.swap_remove(index))
    }

    /// `take`の取り消し。`take`がcapacityを残すため失敗しない。
    fn restore(&mut self, owned: OwnedFrame) {
        self.frames.push(owned);
    }
}

impl Default for AddressSpaceStorage {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedFrame {
    physical: PhysAddr,
}

impl MappedFrame {
    pub const fn physical(self) -> PhysAddr {
        self.physical
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmError<E> {
    OutOfFrames,
    CapacityExceeded,
    AlreadyMapped,
    NotMapped,
    Address(AddressError),
    Pte(PteError),
    Store(E),
}

pub struct AddressSpaceBuilder<'alloc, 'memory, M: FrameStore> {
    allocator: &'alloc mut dyn FrameSource,
    memory: &'memory mut M,
    storage: Option<AddressSpaceStorage>,
    root: PhysAddr,
    allocator_id: u64,
}

impl<'alloc, 'memory, M: FrameStore> AddressSpaceBuilder<'alloc, 'memory, M> {
    /// 空の所有権台帳を内部に作り、root page table frameを割り当てる。
    /// 台帳はspace専用にbuilderが所有するため、共有arenaの事前検査は要らない。
    pub fn new(
        allocator: &'alloc mut dyn FrameSource,
        memory: &'memory mut M,
    ) -> Result<Self, VmError<M::Error>> {
        let mut storage = AddressSpaceStorage::new();
        let frame = allocator.allocate().ok_or(VmError::OutOfFrames)?;
        let frame_start = frame.start();
        let root = match PhysAddr::try_new(frame_start as u64) {
            Ok(root) => root,
            Err(error) => {
                let _ = allocator.deallocate(frame);
                return Err(VmError::Address(error));
            }
        };
        if let Err((error, frame)) = storage.push(frame, FrameKind::PageTable) {
            let _ = allocator.deallocate(frame);
            return Err(error);
        }
        if let Err(error) = memory.zero_frame(frame_start) {
            let owned = storage.pop().expect("newly pushed root frame exists");
            let _ = allocator.deallocate(owned.frame);
            return Err(VmError::Store(error));
        }

        Ok(Self {
            allocator_id: allocator.allocator_id(),
            allocator,
            memory,
            storage: Some(storage),
            root,
        })
    }

    pub fn root(&self) -> PhysAddr {
        self.root
    }

    pub fn map_new_zeroed(
        &mut self,
        page: VirtPage,
        flags: PageFlags,
    ) -> Result<MappedFrame, VmError<M::Error>> {
        self.map_new_zeroed_with_kind(page, flags, FrameKind::User)
    }

    pub(crate) fn map_new_zeroed_with_kind(
        &mut self,
        page: VirtPage,
        flags: PageFlags,
        kind: FrameKind,
    ) -> Result<MappedFrame, VmError<M::Error>> {
        let table = self.walk_to_leaf_table(page)?;
        let leaf_index = page.vpn()[0];
        let old = self.read_entry(table, leaf_index)?;
        if old.is_valid() {
            return Err(VmError::AlreadyMapped);
        }

        let physical = self.allocate_zeroed(kind)?;
        let ppn = PhysPageNum::from_start(physical.as_u64()).map_err(VmError::Address)?;
        let leaf = PageTableEntry::leaf(ppn, flags).map_err(VmError::Pte)?;
        if let Err(error) = self
            .memory
            .write_u64(table.as_u64() as usize, leaf_index, leaf.bits())
        {
            self.release_last(physical);
            return Err(VmError::Store(error));
        }

        Ok(MappedFrame { physical })
    }

    pub(crate) fn copy_into(
        &mut self,
        mapped: MappedFrame,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), M::Error> {
        let frame_start = usize::try_from(mapped.physical.as_u64())
            .expect("mapped frames originate from usize allocator addresses");
        self.memory.copy_into(frame_start, offset, bytes)
    }

    pub fn map_borrowed(
        &mut self,
        page: VirtPage,
        physical: PhysAddr,
        flags: PageFlags,
    ) -> Result<(), VmError<M::Error>> {
        let ppn = PhysPageNum::from_start(physical.as_u64()).map_err(VmError::Address)?;
        let table = self.walk_to_leaf_table(page)?;
        let leaf_index = page.vpn()[0];
        let old = self.read_entry(table, leaf_index)?;
        if old.is_valid() {
            return Err(VmError::AlreadyMapped);
        }

        let leaf = PageTableEntry::leaf(ppn, flags).map_err(VmError::Pte)?;
        self.memory
            .write_u64(table.as_u64() as usize, leaf_index, leaf.bits())
            .map_err(VmError::Store)
    }

    /// `page`から2 MiBを、`physical`から始まる2 MiBへ借用のmegapage
    /// （level 1 leaf）として写す。両方とも2 MiB境界でなければ
    /// `Address`の誤り、既に何かが写っていれば`AlreadyMapped`。借用leafは
    /// `map_borrowed`と同じく台帳に載らない。
    pub fn map_borrowed_mega(
        &mut self,
        page: VirtPage,
        physical: PhysAddr,
        flags: PageFlags,
    ) -> Result<(), VmError<M::Error>> {
        let mega = crate::vm::kernel::MEGAPAGE_SIZE as u64;
        if !page.start().as_u64().is_multiple_of(mega) || !physical.as_u64().is_multiple_of(mega) {
            return Err(VmError::Address(crate::vm::AddressError::Unaligned));
        }
        let ppn = PhysPageNum::from_start(physical.as_u64()).map_err(VmError::Address)?;
        let vpn = page.vpn();
        let root_entry = self.read_entry(self.root, vpn[2])?;
        let table = if root_entry.is_valid() {
            if root_entry.is_leaf() {
                return Err(VmError::AlreadyMapped);
            }
            root_entry.ppn().map_err(VmError::Pte)?.start()
        } else {
            let child = self.allocate_zeroed(FrameKind::PageTable)?;
            let child_ppn = PhysPageNum::from_start(child.as_u64()).map_err(VmError::Address)?;
            let branch = PageTableEntry::branch(child_ppn).map_err(VmError::Pte)?;
            self.memory
                .write_u64(self.root.as_u64() as usize, vpn[2], branch.bits())
                .map_err(VmError::Store)?;
            child
        };
        if self.read_entry(table, vpn[1])?.is_valid() {
            return Err(VmError::AlreadyMapped);
        }
        let leaf = PageTableEntry::leaf(ppn, flags).map_err(VmError::Pte)?;
        self.memory
            .write_u64(table.as_u64() as usize, vpn[1], leaf.bits())
            .map_err(VmError::Store)
    }

    /// `mapping`を大きさに応じて`map_borrowed_mega`か`map_borrowed`で写す。
    pub fn map_borrowed_any(
        &mut self,
        mapping: crate::vm::KernelMapping,
    ) -> Result<(), VmError<M::Error>> {
        if mapping.is_mega() {
            self.map_borrowed_mega(mapping.page(), mapping.physical(), mapping.flags())
        } else {
            self.map_borrowed(mapping.page(), mapping.physical(), mapping.flags())
        }
    }

    pub fn finish(mut self) -> AddressSpace {
        let storage = self
            .storage
            .take()
            .expect("unfinished builder retains its storage");
        AddressSpace {
            root: self.root,
            storage,
            allocator_id: self.allocator_id,
        }
    }

    fn walk_to_leaf_table(&mut self, page: VirtPage) -> Result<PhysAddr, VmError<M::Error>> {
        let vpn = page.vpn();
        let mut table = self.root;
        for level in [2, 1] {
            let index = vpn[level];
            let entry = self.read_entry(table, index)?;
            if entry.is_valid() {
                if entry.is_leaf() {
                    return Err(VmError::AlreadyMapped);
                }
                table = entry.ppn().map_err(VmError::Pte)?.start();
                continue;
            }

            let child = self.allocate_zeroed(FrameKind::PageTable)?;
            let child_ppn = PhysPageNum::from_start(child.as_u64()).map_err(VmError::Address)?;
            let branch = PageTableEntry::branch(child_ppn).map_err(VmError::Pte)?;
            if let Err(error) = self
                .memory
                .write_u64(table.as_u64() as usize, index, branch.bits())
            {
                self.release_last(child);
                return Err(VmError::Store(error));
            }
            table = child;
        }
        Ok(table)
    }

    fn read_entry(
        &self,
        table: PhysAddr,
        index: usize,
    ) -> Result<PageTableEntry, VmError<M::Error>> {
        let bits = self
            .memory
            .read_u64(table.as_u64() as usize, index)
            .map_err(VmError::Store)?;
        PageTableEntry::from_bits(bits).map_err(VmError::Pte)
    }

    fn allocate_zeroed(&mut self, kind: FrameKind) -> Result<PhysAddr, VmError<M::Error>> {
        let frame = self.allocator.allocate().ok_or(VmError::OutOfFrames)?;
        let frame_start = frame.start();
        let physical = match PhysAddr::try_new(frame_start as u64) {
            Ok(physical) => physical,
            Err(error) => {
                let _ = self.allocator.deallocate(frame);
                return Err(VmError::Address(error));
            }
        };
        if let Err((error, frame)) = self.storage_mut().push(frame, kind) {
            let _ = self.allocator.deallocate(frame);
            return Err(error);
        }
        if let Err(error) = self.memory.zero_frame(frame_start) {
            let owned = self.storage_mut().pop().expect("newly pushed frame exists");
            let _ = self.allocator.deallocate(owned.frame);
            return Err(VmError::Store(error));
        }
        Ok(physical)
    }

    fn release_last(&mut self, physical: PhysAddr) {
        let owned = self
            .storage_mut()
            .pop()
            .expect("failed installation retains its frame");
        debug_assert_eq!(owned.frame.start() as u64, physical.as_u64());
        let _ = self.allocator.deallocate(owned.frame);
    }

    fn storage_mut(&mut self) -> &mut AddressSpaceStorage {
        self.storage
            .as_mut()
            .expect("unfinished builder retains its storage")
    }
}

impl<M: FrameStore> Drop for AddressSpaceBuilder<'_, '_, M> {
    fn drop(&mut self) {
        while let Some(owned) = self.storage.as_mut().and_then(AddressSpaceStorage::pop) {
            let _ = self.allocator.deallocate(owned.frame);
        }
    }
}

pub struct AddressSpace {
    root: PhysAddr,
    storage: AddressSpaceStorage,
    allocator_id: u64,
}

pub struct DestroyError {
    frame_error: FrameError,
    space: AddressSpace,
}

impl DestroyError {
    pub const fn frame_error(&self) -> FrameError {
        self.frame_error
    }

    pub fn into_parts(self) -> (FrameError, AddressSpace) {
        (self.frame_error, self.space)
    }
}

impl fmt::Debug for DestroyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DestroyError")
            .field("frame_error", &self.frame_error)
            .finish_non_exhaustive()
    }
}

impl AddressSpace {
    pub const fn root(&self) -> PhysAddr {
        self.root
    }

    pub(crate) const fn allocator_id(&self) -> u64 {
        self.allocator_id
    }

    /// 台帳が記録する所有frame数。回収経路の診断とhost testの検査に使う。
    pub fn owned_frames(&self) -> usize {
        self.storage.len()
    }

    pub fn translate<M: FrameStore>(
        &self,
        memory: &M,
        address: VirtAddr,
    ) -> Result<(PhysAddr, PageFlags), VmError<M::Error>> {
        let vpn = address.vpn();
        let mut table = self.root;
        for level in [2, 1] {
            let entry = read_entry(memory, table, vpn[level])?;
            if !entry.is_valid() {
                return Err(VmError::NotMapped);
            }
            if entry.is_leaf() {
                // level 1のleafは2 MiBのmegapageで、下位21 bitがoffsetになる。
                // level 2の1 GiB leafはこのkernelが作らないため不正として扱う。
                if level != 1 {
                    return Err(VmError::Pte(PteError::NotLeaf));
                }
                let mask = crate::vm::kernel::MEGAPAGE_SIZE as u64 - 1;
                let flags = entry.flags().map_err(VmError::Pte)?;
                let physical =
                    entry.ppn().map_err(VmError::Pte)?.start().as_u64() + (address.as_u64() & mask);
                return Ok((
                    PhysAddr::try_new(physical).map_err(VmError::Address)?,
                    flags,
                ));
            }
            table = entry.ppn().map_err(VmError::Pte)?.start();
        }

        let leaf = read_entry(memory, table, vpn[0])?;
        if !leaf.is_valid() {
            return Err(VmError::NotMapped);
        }
        if !leaf.is_leaf() {
            return Err(VmError::Pte(PteError::NotLeaf));
        }
        let flags = leaf.flags().map_err(VmError::Pte)?;
        let physical =
            leaf.ppn().map_err(VmError::Pte)?.start().as_u64() + address.page_offset() as u64;
        Ok((
            PhysAddr::try_new(physical).map_err(VmError::Address)?,
            flags,
        ))
    }

    /// identity写像のsupervisor leaf（借用したkernel mapping）を1page外す。
    /// kernel trap stackのguard pageを、そのstackで動くaddress spaceから消すために使う。
    /// 未写像のpage、identityでないleaf、`U=1`のleafには触れず`false`を返す。
    /// pageが2 MiBのmegapageの中にあれば、まずそのmegapageを同じ写像の
    /// 4 KiB leaf 512個のtableへ分割する。分割用のtableは`allocator`から
    /// 確保して台帳へ載せるため`destroy`が回収し、他のaddress spaceの
    /// megapageには影響しない。借用leaf自体は台帳に載らない。
    /// inactiveなspaceへ使う前提であり、activeなspaceでは呼び出し側が`sfence.vma`する。
    pub fn unmap_identity<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        page: VirtPage,
    ) -> Result<bool, VmError<M::Error>> {
        let address = page.start();
        let (physical, flags) = match self.translate(memory, address) {
            Ok(found) => found,
            Err(VmError::NotMapped) => return Ok(false),
            Err(error) => return Err(error),
        };
        if physical.as_u64() != address.as_u64() || flags.user() {
            return Ok(false);
        }
        // `translate`が成功したので、途中のbranchはすべて有効である。
        let vpn = address.vpn();
        let l1 = read_entry(memory, self.root, vpn[2])?
            .ppn()
            .map_err(VmError::Pte)?
            .start();
        let l1_entry = read_entry(memory, l1, vpn[1])?;
        let table = if l1_entry.is_leaf() {
            self.split_megapage(allocator, memory, l1, vpn[1], l1_entry)?
        } else {
            l1_entry.ppn().map_err(VmError::Pte)?.start()
        };
        memory
            .write_u64(table.as_u64() as usize, vpn[0], 0)
            .map_err(VmError::Store)?;
        Ok(true)
    }

    /// `l1`のslot `index`にあるmegapage leaf `mega`を、同じ物理範囲と権限の
    /// 4 KiB leaf 512個を持つ新しいtableへ置き換え、そのtableを返す。tableを
    /// 埋め終えてからbranchへ差し替えるため、途中で失敗してもmegapageは
    /// 元のまま残り、確保したtableは台帳から外してallocatorへ返す。
    fn split_megapage<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        l1: PhysAddr,
        index: usize,
        mega: PageTableEntry,
    ) -> Result<PhysAddr, VmError<M::Error>> {
        if allocator.allocator_id() != self.allocator_id {
            return Err(VmError::OutOfFrames);
        }
        let mark = self.storage.len();
        let result = (|| {
            let table = self.push_zeroed(allocator, memory, FrameKind::PageTable)?;
            let flags = mega.flags().map_err(VmError::Pte)?;
            let base = mega.ppn().map_err(VmError::Pte)?.start().as_u64();
            for slot in 0..512usize {
                let start = base + (slot * crate::memory::frame::PAGE_SIZE) as u64;
                let ppn = PhysPageNum::from_start(start).map_err(VmError::Address)?;
                let leaf = PageTableEntry::leaf(ppn, flags).map_err(VmError::Pte)?;
                memory
                    .write_u64(table.as_u64() as usize, slot, leaf.bits())
                    .map_err(VmError::Store)?;
            }
            let table_ppn = PhysPageNum::from_start(table.as_u64()).map_err(VmError::Address)?;
            let branch = PageTableEntry::branch(table_ppn).map_err(VmError::Pte)?;
            memory
                .write_u64(l1.as_u64() as usize, index, branch.bits())
                .map_err(VmError::Store)?;
            Ok(table)
        })();
        if result.is_err() {
            while self.storage.len() > mark {
                let owned = self.storage.pop().expect("len above mark");
                let _ = allocator.deallocate(owned.frame);
            }
        }
        result
    }

    /// `finish`後のspaceから、台帳が所有するuser frame（`FrameKind::User`）の
    /// leafを1page外してframeをallocatorへ返す（`sbrk`のheap縮小）。
    /// 未写像のpageと、借用leafやstackなど台帳のuser frameでないleafには
    /// 触れず`false`を返す。中間page tableは残し、`destroy`が回収する。
    /// allocatorが返却を拒んだ場合はPTEと台帳を元に戻してerrorを返す。
    /// activeなspaceでは呼び出し側が`sfence.vma`で古い翻訳を捨てる。
    pub fn unmap_owned_user<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        page: VirtPage,
    ) -> Result<bool, VmError<M::Error>> {
        if allocator.allocator_id() != self.allocator_id {
            return Err(VmError::OutOfFrames);
        }
        let address = page.start();
        let physical = match self.translate(memory, address) {
            Ok((physical, _)) => physical.as_u64() as usize,
            Err(VmError::NotMapped) => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(owned) = self.storage.take(physical, FrameKind::User) else {
            return Ok(false);
        };
        // `translate`が成功したので、途中のbranchはすべて有効である。
        let vpn = address.vpn();
        let mut table = self.root;
        for level in [2, 1] {
            table = read_entry(memory, table, vpn[level])?
                .ppn()
                .map_err(VmError::Pte)?
                .start();
        }
        let leaf = match memory.read_u64(table.as_u64() as usize, vpn[0]) {
            Ok(leaf) => leaf,
            Err(error) => {
                self.storage.restore(owned);
                return Err(VmError::Store(error));
            }
        };
        if let Err(error) = memory.write_u64(table.as_u64() as usize, vpn[0], 0) {
            self.storage.restore(owned);
            return Err(VmError::Store(error));
        }
        let OwnedFrame { frame, kind } = owned;
        if let Err((_, frame)) = allocator.deallocate_recoverable(frame) {
            let _ = memory.write_u64(table.as_u64() as usize, vpn[0], leaf);
            self.storage.restore(OwnedFrame { frame, kind });
            return Err(VmError::OutOfFrames);
        }
        Ok(true)
    }

    /// `finish`後のspaceへzero済みの新しいuser frameを1page追加でmapする
    /// （`sbrk`のheap成長）。所有権はbuilderと同じく台帳へ記録し、
    /// 途中で確保した中間page tableも含める。失敗時はこの呼び出しで
    /// 書いたbranch PTEを消し、確保したframeをすべてallocatorへ返すため、
    /// spaceと台帳は呼び出し前の状態に戻る。
    pub fn map_new_zeroed<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        page: VirtPage,
        flags: PageFlags,
    ) -> Result<MappedFrame, VmError<M::Error>> {
        // 別allocatorのframeを台帳へ混ぜると`destroy`が返却先を誤るため拒否する。
        if allocator.allocator_id() != self.allocator_id {
            return Err(VmError::OutOfFrames);
        }
        let mark = self.storage.len();
        let mut linked: [Option<(PhysAddr, usize)>; 2] = [None; 2];
        let result = self.try_map_new_zeroed(allocator, memory, page, flags, &mut linked);
        if result.is_err() {
            for (table, index) in linked.iter().rev().flatten() {
                let _ = memory.write_u64(table.as_u64() as usize, *index, 0);
            }
            while self.storage.len() > mark {
                let owned = self.storage.pop().expect("len above mark");
                let _ = allocator.deallocate(owned.frame);
            }
        }
        result
    }

    fn try_map_new_zeroed<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        page: VirtPage,
        flags: PageFlags,
        linked: &mut [Option<(PhysAddr, usize)>; 2],
    ) -> Result<MappedFrame, VmError<M::Error>> {
        let vpn = page.vpn();
        let mut table = self.root;
        for (slot, level) in [2, 1].into_iter().enumerate() {
            let index = vpn[level];
            let entry = read_entry(memory, table, index)?;
            if entry.is_valid() {
                if entry.is_leaf() {
                    return Err(VmError::AlreadyMapped);
                }
                table = entry.ppn().map_err(VmError::Pte)?.start();
                continue;
            }
            let child = self.push_zeroed(allocator, memory, FrameKind::PageTable)?;
            let child_ppn = PhysPageNum::from_start(child.as_u64()).map_err(VmError::Address)?;
            let branch = PageTableEntry::branch(child_ppn).map_err(VmError::Pte)?;
            memory
                .write_u64(table.as_u64() as usize, index, branch.bits())
                .map_err(VmError::Store)?;
            linked[slot] = Some((table, index));
            table = child;
        }

        let leaf_index = vpn[0];
        if read_entry(memory, table, leaf_index)?.is_valid() {
            return Err(VmError::AlreadyMapped);
        }
        let physical = self.push_zeroed(allocator, memory, FrameKind::User)?;
        let ppn = PhysPageNum::from_start(physical.as_u64()).map_err(VmError::Address)?;
        let leaf = PageTableEntry::leaf(ppn, flags).map_err(VmError::Pte)?;
        memory
            .write_u64(table.as_u64() as usize, leaf_index, leaf.bits())
            .map_err(VmError::Store)?;
        Ok(MappedFrame { physical })
    }

    /// frameを確保して台帳へ積み、zeroする。台帳へ積んだ後の失敗は
    /// `map_new_zeroed`のrollbackがpopして返す。
    fn push_zeroed<M: FrameStore>(
        &mut self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        kind: FrameKind,
    ) -> Result<PhysAddr, VmError<M::Error>> {
        let frame = allocator.allocate().ok_or(VmError::OutOfFrames)?;
        let frame_start = frame.start();
        let physical = match PhysAddr::try_new(frame_start as u64) {
            Ok(physical) => physical,
            Err(error) => {
                let _ = allocator.deallocate(frame);
                return Err(VmError::Address(error));
            }
        };
        if let Err((error, frame)) = self.storage.push(frame, kind) {
            let _ = allocator.deallocate(frame);
            return Err(error);
        }
        memory.zero_frame(frame_start).map_err(VmError::Store)?;
        Ok(physical)
    }

    pub fn destroy(mut self, allocator: &mut dyn FrameSource) -> Result<(), DestroyError> {
        if allocator.allocator_id() != self.allocator_id {
            return Err(DestroyError {
                frame_error: FrameError::WrongAllocator,
                space: self,
            });
        }

        while let Some(owned) = self.storage.pop() {
            let OwnedFrame { frame, kind } = owned;
            if let Err((frame_error, frame)) = allocator.deallocate_recoverable(frame) {
                self.storage.restore_last(OwnedFrame { frame, kind });
                return Err(DestroyError {
                    frame_error,
                    space: self,
                });
            }
        }
        Ok(())
    }
}

fn read_entry<M: FrameStore>(
    memory: &M,
    table: PhysAddr,
    index: usize,
) -> Result<PageTableEntry, VmError<M::Error>> {
    let bits = memory
        .read_u64(table.as_u64() as usize, index)
        .map_err(VmError::Store)?;
    PageTableEntry::from_bits(bits).map_err(VmError::Pte)
}

#[cfg(test)]
mod tests;
