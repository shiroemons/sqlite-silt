#![forbid(unsafe_code)]
//! どの行も直接参照できるよう、各列の全値が収まる幅を選ぶ。

use silt_engine::format::{
    EXTERNAL_ID_COLUMN, FastFieldKind, FastFieldMeta, SectionKind, field_length_column_name,
};
use silt_engine::geo::{GEO_LAT_COLUMN, GEO_LNG_COLUMN};

use super::{BuildAccumulator, BuildSchema, pad_to_8};
use crate::{BuildError, Result};

pub(super) struct Columns {
    pub(super) bytes: Vec<u8>,
    pub(super) metas: Vec<FastFieldMeta>,
    pub(super) kind: SectionKind,
}

impl Columns {
    fn append(
        &mut self,
        name: String,
        kind: FastFieldKind,
        write: impl FnOnce(&mut Vec<u8>),
    ) -> Result<()> {
        let offset = pad_to_8(&mut self.bytes)?;
        let start = self.bytes.len();
        write(&mut self.bytes);
        let len = u64::try_from(self.bytes.len().saturating_sub(start))
            .map_err(|_| BuildError::InvalidSchema("column exceeds u64".to_owned()))?;
        self.metas.push(FastFieldMeta {
            name,
            kind,
            offset,
            len,
        });
        Ok(())
    }

    fn coordinate(&mut self, name: &str, values: &[f64], compact: bool) -> Result<()> {
        // 緯度・経度を並べ替えにも使う場合は同じ列を参照できる。欠損や符号付きゼロも区別する。
        if compact
            && let Some(col) = self.metas.iter().find(|col| {
                if col.kind != FastFieldKind::F64 {
                    return false;
                }
                let start = usize::try_from(col.offset.as_u64()).unwrap_or(usize::MAX);
                self.bytes
                    .get(start..start.saturating_add(size_of_val(values)))
                    .is_some_and(|raw| {
                        raw.as_chunks::<8>()
                            .0
                            .iter()
                            .copied()
                            .eq(values.iter().map(|n| n.to_le_bytes()))
                    })
            })
        {
            self.metas.push(FastFieldMeta {
                name: name.to_owned(),
                ..col.clone()
            });
            return Ok(());
        }
        self.append(name.to_owned(), FastFieldKind::F64, |out| {
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        })
    }
}

// 負数を符号なしで見ると必ず最上位ビットが立つので、元の 8 バイト幅が選ばれる。
fn write_integers(out: &mut Vec<u8>, values: impl Iterator<Item = u64> + Clone) {
    let bits = values.clone().fold(0, |mask, v| mask | v);
    match bits {
        0..=255 => out.extend(values.map(|v| {
            let [byte, ..] = v.to_le_bytes();
            byte
        })),
        256..=65_535 => {
            for v in values {
                let [a, b, ..] = v.to_le_bytes();
                out.extend_from_slice(&[a, b]);
            }
        }
        65_536..=4_294_967_295 => {
            for v in values {
                let [a, b, c, d, ..] = v.to_le_bytes();
                out.extend_from_slice(&[a, b, c, d]);
            }
        }
        _ => {
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

pub(super) fn encode(
    schema: &BuildSchema,
    acc: &BuildAccumulator,
    ids: Vec<u8>,
) -> Result<Columns> {
    let mut columns = Columns {
        bytes: Vec::new(),
        metas: Vec::new(),
        kind: SectionKind::FastFields,
    };
    columns.append(EXTERNAL_ID_COLUMN.to_owned(), FastFieldKind::I64, |out| {
        if schema.compact {
            write_integers(
                out,
                ids.as_chunks::<8>()
                    .0
                    .iter()
                    .copied()
                    .map(u64::from_le_bytes),
            );
        } else {
            *out = ids;
        }
    })?;
    for (field, lengths) in schema.text_fields.iter().zip(&acc.field_lengths) {
        columns.append(
            field_length_column_name(field.id),
            FastFieldKind::U32,
            |out| {
                if schema.compact {
                    write_integers(out, lengths.iter().copied().map(u64::from));
                } else {
                    for len in lengths {
                        out.extend_from_slice(&len.to_le_bytes());
                    }
                }
            },
        )?;
    }
    for (spec, raw) in schema.fast_fields.iter().zip(&acc.fast_buffers) {
        columns.append(spec.name.clone(), spec.kind, |out| match spec.kind {
            FastFieldKind::I64 if schema.compact => {
                write_integers(
                    out,
                    raw.as_chunks::<8>()
                        .0
                        .iter()
                        .copied()
                        .map(u64::from_le_bytes),
                );
            }
            FastFieldKind::U32 if schema.compact => {
                let values = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_le_bytes);
                write_integers(out, values.map(u64::from));
            }
            _ => out.extend_from_slice(raw),
        })?;
    }
    if acc.has_geo {
        columns.coordinate(GEO_LAT_COLUMN, &acc.geo_lats, schema.compact)?;
        columns.coordinate(GEO_LNG_COLUMN, &acc.geo_lngs, schema.compact)?;
    }
    if columns
        .metas
        .iter()
        .any(|col| col.len < u64::from(acc.doc_count).saturating_mul(col.kind.element_size()))
    {
        columns.kind = SectionKind::CompactFastFields;
    }
    Ok(columns)
}
