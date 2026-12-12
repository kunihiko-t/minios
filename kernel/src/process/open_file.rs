//! process横断のopen file table。
//!
//! `open`と`create`は`FileFd`（FAT32の位置記述子、offset、方向）をこのtableへ
//! 置き、fd tableのslotは`FdEntry::File { id }`でそのidだけを持つ。`dup2`と
//! `spawn`で複製したslotは同じidを指すため、POSIXのopen file descriptionと
//! 同じくoffsetと位置記述子を共有する。slotの生死はpipeと同じく全processの
//! fd tableが持つ参照から派生し、参照の無いslotは次の割り当てで再利用する。

use alloc::vec;
use alloc::vec::Vec;

use crate::storage::fat32::FileDesc;
use crate::user::syscall::FD_TABLE_LEN;

use super::MAX_PROCS;

/// tableのslot数。全processのfd slotがすべて別の記述を指しても足りるため、
/// fdを割り当てられる限り記述の割り当ては失敗しない。
pub const MAX_OPEN_FILE_DESCRIPTIONS: usize = MAX_PROCS * FD_TABLE_LEN;

/// slotごとの印。参照の有無や照合の結果をidで引く。
pub(crate) type OpenFileMarks = [bool; MAX_OPEN_FILE_DESCRIPTIONS];

/// `open`/`create`が作るopen file description。
/// `desc`はFAT32の位置記述子、`offset`は次に読み書きするbyte位置、
/// `writable`は`create`由来の記述を示す。記述はread専用またはwrite専用で、
/// 両方は許さない。
#[derive(Debug, Clone, Copy)]
pub struct FileFd {
    desc: FileDesc,
    offset: u64,
    writable: bool,
}

impl FileFd {
    /// offset 0から読み書きする新しい記述。
    pub(crate) const fn new(desc: FileDesc, writable: bool) -> Self {
        Self {
            desc,
            offset: 0,
            writable,
        }
    }

    /// この記述が指すfileのFAT32位置記述子。
    pub const fn desc(&self) -> &FileDesc {
        &self.desc
    }

    /// `write_range`がsizeやfirst_clusterをwrite-backするための可変参照。
    pub fn desc_mut(&mut self) -> &mut FileDesc {
        &mut self.desc
    }

    /// 次に読み書きするbyte位置。
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// offsetを直接設定する。`lseek`が使う。
    pub fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }

    /// 処理したbyte数だけoffsetを進める。`read`/`write`が使う。
    pub fn advance(&mut self, count: u64) {
        self.offset += count;
    }

    /// `create`由来で`write`を受理する記述かどうか。
    pub const fn writable(&self) -> bool {
        self.writable
    }
}

/// open file descriptionの集合。idはslot indexそのものである。
/// slotはheapへ一度だけ確保し、以後のreallocは起きない。
pub(crate) struct OpenFileTable {
    slots: Vec<Option<FileFd>>,
}

impl OpenFileTable {
    pub(crate) fn new() -> Self {
        Self {
            slots: vec![None; MAX_OPEN_FILE_DESCRIPTIONS],
        }
    }

    pub(crate) fn get(&self, id: usize) -> Option<&FileFd> {
        self.slots.get(id)?.as_ref()
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut FileFd> {
        self.slots.get_mut(id)?.as_mut()
    }

    /// `live`に印の無いslot（空か、どのfdからも参照されないslot）へ`file`を
    /// 置き、そのidを返す。全slotが参照されていれば`None`。
    pub(crate) fn claim(&mut self, file: FileFd, live: &OpenFileMarks) -> Option<usize> {
        let id = live.iter().position(|&referenced| !referenced)?;
        self.slots[id] = Some(file);
        Some(id)
    }

    /// `location`のdir entryを指す記述の印。`unlink`の失効がfd slotとの
    /// 照合に使う。
    pub(crate) fn marks_at(&self, location: (u32, u32)) -> OpenFileMarks {
        let mut marks = [false; MAX_OPEN_FILE_DESCRIPTIONS];
        for (mark, slot) in marks.iter_mut().zip(&self.slots) {
            *mark = slot
                .as_ref()
                .is_some_and(|file| file.desc.dir_location() == location);
        }
        marks
    }

    /// `location`のdir entryを指すすべての記述の位置記述子へ`f`を適用する。
    /// 参照の無いslotも含むが、どのfdからも辿れないため結果は観測されない。
    pub(crate) fn for_each_at(&mut self, location: (u32, u32), mut f: impl FnMut(&mut FileDesc)) {
        for file in self.slots.iter_mut().flatten() {
            if file.desc.dir_location() == location {
                f(&mut file.desc);
            }
        }
    }

    /// `id`の記述が持つ先頭clusterとsizeを、同じdir entryを指す他の記述へ
    /// 写す。同じfileを別々に開いた記述が、どれかへの書き込みで作られたり
    /// 伸びたりしたchainを共有し、古いchainへ書いてclusterを漏らさない。
    pub(crate) fn share_content(&mut self, id: usize) {
        let Some(source) = self.get(id).map(|file| file.desc) else {
            return;
        };
        self.for_each_at(source.dir_location(), |desc| desc.follow(&source));
    }
}
