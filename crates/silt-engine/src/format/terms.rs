#![forbid(unsafe_code)]
//! 語の表を直接引けるよう、短いリストは 8 バイト、収まらないものだけ別表を使う。

use super::{SectionKind, TERM_ENTRY_SIZE, TermTableEntry, read_u16_le, read_u32_le, read_u64_le};
use crate::error::{Result, SiltError};
use crate::postings::{BLOCK_DOCS, BLOCK_HEADER_SIZE};
use crate::types::{ByteOffset, TermId, to_index};

const SLOT: usize = 8;
const EXTRA: usize = 16;

fn invalid() -> SiltError {
    SiltError::InvalidFormat("invalid compact term table".to_owned())
}

/// 転置リストの共有後に決まるオフセットを、語 ID 順に受け取る。
#[derive(Debug)]
pub struct TermTableWriter {
    compact: bool,
    slots: Vec<u8>,
    extra: Vec<u8>,
}

impl TermTableWriter {
    /// 語数が既知なので主表の再確保を避ける。
    ///
    /// # Errors
    /// 主表のサイズがアドレス空間に収まらない場合やメモリ不足の場合に失敗する。
    pub fn new(terms: usize, compact: bool) -> Result<Self> {
        let width = if compact { SLOT } else { TERM_ENTRY_SIZE };
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(terms.saturating_mul(width))
            .map_err(|err| {
                SiltError::InvalidFormat(format!("cannot allocate term table: {err}"))
            })?;
        Ok(Self {
            compact,
            slots,
            extra: Vec::new(),
        })
    }

    /// # Errors
    /// ブロック数が文書頻度と合わない場合や別表の上限を超えた場合に失敗する。
    pub fn push(&mut self, entry: TermTableEntry) -> Result<()> {
        if !self.compact {
            self.slots.extend_from_slice(&entry.encode());
            return Ok(());
        }
        check_entry(entry)?;
        let (offset, df, len) = if let (Ok(offset), Ok(df), Ok(len)) = (
            u32::try_from(entry.posting_offset.as_u64()),
            u8::try_from(entry.df),
            u8::try_from(entry.posting_len),
        ) {
            (offset, df, len)
        } else {
            let index = u32::try_from(self.extra.len() / EXTRA).map_err(|_| invalid())?;
            self.extra.extend_from_slice(&entry.df.to_le_bytes());
            self.extra
                .extend_from_slice(&entry.posting_len.to_le_bytes());
            self.extra
                .extend_from_slice(&entry.posting_offset.as_u64().to_le_bytes());
            (index, 0, 0)
        };
        self.slots.extend_from_slice(&offset.to_le_bytes());
        self.slots.extend_from_slice(&[df, len]);
        self.slots
            .extend_from_slice(&entry.max_score_q16.to_le_bytes());
        Ok(())
    }

    /// 通常の語の表と同じく、セクションを一つだけ書く。
    #[must_use]
    pub fn finish(mut self) -> (SectionKind, Vec<u8>) {
        if self.compact {
            self.slots.extend_from_slice(&self.extra);
            (SectionKind::CompactTermTable, self.slots)
        } else {
            (SectionKind::TermTable, self.slots)
        }
    }
}

fn blocks(df: u32) -> u32 {
    df.div_ceil(u32::try_from(BLOCK_DOCS).unwrap_or(128))
}

fn check_entry(entry: TermTableEntry) -> Result<()> {
    if entry.df == 0
        || entry.reserved != 0
        || entry.block_count != blocks(entry.df)
        || to_index(entry.posting_len)
            < to_index(entry.block_count).saturating_mul(BLOCK_HEADER_SIZE)
    {
        return Err(invalid());
    }
    Ok(())
}

/// 起動時は表の境界だけを検査し、別表の参照は検索時に検査する。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Layout {
    Plain,
    Compact { split: usize },
}

impl Layout {
    pub(crate) fn parse(compact: bool, len: usize, count: u32) -> Result<Self> {
        let count = to_index(count);
        if !compact {
            if count.checked_mul(TERM_ENTRY_SIZE) != Some(len) {
                return Err(SiltError::InvalidFormat(
                    "term table length mismatch".to_owned(),
                ));
            }
            return Ok(Self::Plain);
        }
        let split = count.checked_mul(SLOT).ok_or_else(invalid)?;
        let rest = len.checked_sub(split).ok_or_else(invalid)?;
        if !rest.is_multiple_of(EXTRA) || rest / EXTRA > count {
            return Err(invalid());
        }
        Ok(Self::Compact { split })
    }

    #[inline]
    pub(crate) fn read(self, bytes: &[u8], id: TermId) -> Result<TermTableEntry> {
        let idx = to_index(id.as_u32());
        let Self::Compact { split } = self else {
            let raw = bytes
                .get(idx.saturating_mul(TERM_ENTRY_SIZE)..)
                .ok_or_else(invalid)?;
            return TermTableEntry::decode(raw);
        };
        let (slots, extra) = bytes.split_at_checked(split).ok_or_else(invalid)?;
        let slot = slots.as_chunks::<SLOT>().0.get(idx).ok_or_else(invalid)?;
        let offset = read_u32_le(slot, 0)?;
        let [_, _, _, _, df, len, _, _] = *slot;
        let (df, posting_len, posting_offset) = if df == 0 {
            if len != 0 {
                return Err(invalid());
            }
            let full = extra
                .as_chunks::<EXTRA>()
                .0
                .get(to_index(offset))
                .ok_or_else(invalid)?;
            (
                read_u32_le(full, 0)?,
                read_u32_le(full, 4)?,
                read_u64_le(full, 8)?,
            )
        } else {
            (u32::from(df), u32::from(len), u64::from(offset))
        };
        let entry = TermTableEntry {
            df,
            posting_len,
            posting_offset: ByteOffset(posting_offset),
            max_score_q16: read_u16_le(slot, 6)?,
            reserved: 0,
            block_count: blocks(df),
        };
        check_entry(entry)?;
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_and_extended_records_preserve_every_field() -> Result<()> {
        let entry = |df, posting_len, offset| TermTableEntry {
            df,
            posting_len,
            posting_offset: ByteOffset(offset),
            max_score_q16: u16::MAX,
            reserved: 0,
            block_count: blocks(df),
        };
        let entries = [
            entry(1, 20, 0),
            entry(255, 255, u64::from(u32::MAX)),
            entry(256, 255, 10),
            entry(31, 256, 200),
            entry(1, 20, 1 << 32),
            entry(128, 110, 0),
        ];
        let mut writer = TermTableWriter::new(entries.len(), true)?;
        for item in entries {
            writer.push(item)?;
        }
        let (kind, bytes) = writer.finish();
        assert_eq!(kind, SectionKind::CompactTermTable);
        assert_eq!(bytes.len(), 6 * SLOT + 3 * EXTRA);
        let layout = Layout::parse(true, bytes.len(), 6)?;
        for (id, item) in (0..).zip(entries) {
            assert_eq!(layout.read(&bytes, TermId(id))?, item);
        }
        assert!(layout.read(&bytes, TermId(6)).is_err());
        Ok(())
    }

    #[test]
    fn rejects_partial_tables_and_bad_exception_references() -> Result<()> {
        for len in [0, 7, 9, 23, 40] {
            assert!(Layout::parse(true, len, 1).is_err());
        }
        let layout = Layout::parse(true, SLOT, 1)?;
        for slot in [
            [0; SLOT],
            [0, 0, 0, 0, 0, 25, 0, 0],
            [0, 0, 0, 0, 1, 0, 0, 0],
        ] {
            assert!(layout.read(&slot, TermId(0)).is_err());
        }
        Ok(())
    }
}
