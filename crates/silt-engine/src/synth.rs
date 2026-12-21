#![forbid(unsafe_code)]
//! Deterministic Japanese + ASCII e-commerce synthetic catalog generator (10K / 1M presets).
//!
//! Designed to stream up to millions of items in O(1) memory with identical output across
//! architectures (`macOS ARM64`, `Linux x86_64`, `Linux ARM64`).

use crate::error::{Result, SiltError};
use crate::types::DocId;

/// Default deterministic PRNG seed for reproducible benchmarks and differential tests.
pub const DEFAULT_SEED: u64 = 0x5117_2026_CAFE_BABE;

/// Starting external ID offset (`external_id = EXTERNAL_ID_BASE + doc_id`).
pub const EXTERNAL_ID_BASE: i64 = 100_000;

/// Named dataset size presets matching `docs/milestones.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogPreset {
    /// 10,000 items (CI fast path & differential test suite).
    Small10k,
    /// 1,000,000 items (local / nightly scale benchmark).
    Medium1m,
    /// 5,000,000 items (stretch scale benchmark).
    Large5m,
    /// Arbitrary custom document count.
    Custom(u32),
}

impl CatalogPreset {
    /// Returns the total number of documents in this preset.
    #[must_use]
    pub const fn doc_count(self) -> u32 {
        match self {
            Self::Small10k => 10_000,
            Self::Medium1m => 1_000_000,
            Self::Large5m => 5_000_000,
            Self::Custom(n) => n,
        }
    }

    /// Parses a CLI preset string (`"10k"`, `"50k"`, `"100k"`, `"1m"`, `"5m"`, `<N>k`, `<N>m`,
    /// or an unsigned integer).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the preset string is unrecognized, overflows `u32`,
    /// or is zero.
    pub fn parse(raw: &str) -> Result<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "10k" => Ok(Self::Small10k),
            "1m" => Ok(Self::Medium1m),
            "5m" => Ok(Self::Large5m),
            other => {
                let (digits, mult) = match (other.strip_suffix('k'), other.strip_suffix('m')) {
                    (Some(prefix), _) => (prefix, 1_000_u32),
                    (None, Some(prefix)) => (prefix, 1_000_000_u32),
                    (None, None) => (other, 1_u32),
                };
                let base = digits.parse::<u32>().map_err(|err| {
                    SiltError::InvalidQuery(format!(
                        "invalid catalog preset `{raw}` (expected e.g. `10k`, `50k`, `100k`, `1m`, `5m`, or positive u32): {err}"
                    ))
                })?;
                let count = base.checked_mul(mult).ok_or_else(|| {
                    SiltError::InvalidQuery(format!("catalog preset `{raw}` overflows u32"))
                })?;
                if count == 0 {
                    return Err(SiltError::InvalidQuery(
                        "catalog preset count must be >= 1".to_owned(),
                    ));
                }
                Ok(Self::Custom(count))
            }
        }
    }
}

/// Single generated e-commerce catalog item (~500B–1KB average payload).
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticItem {
    /// Internal zero-based document identifier (`0..doc_count`).
    pub doc_id: DocId,
    /// External primary key (`100_000 + doc_id`).
    pub external_id: i64,
    /// Japanese + ASCII product title.
    pub title: String,
    /// Brand display name.
    pub brand_name: String,
    /// Short-to-medium product description.
    pub description: String,
    /// Category facet ID.
    pub category_id: u32,
    /// Brand facet ID.
    pub brand_id: u32,
    /// Color facet ID.
    pub color_id: u32,
    /// Condition facet ID (`1` = new, `2` = refurbished, `3` = outlet).
    pub condition_id: u32,
    /// Price in JPY.
    pub price_yen: i64,
    /// Rolling 30-day sales count.
    pub sales_30d: f32,
    /// Normalized freshness score in `0.0..=1.0`.
    pub freshness: f32,
    /// Average review rating multiplied by 10 (`30..=50`).
    pub rating_x10: u32,
}

impl SyntheticItem {
    /// Returns the approximate raw UTF-8 byte size of text fields plus scalar metadata.
    #[must_use]
    pub const fn approx_byte_len(&self) -> usize {
        self.title
            .len()
            .saturating_add(self.brand_name.len())
            .saturating_add(self.description.len())
            .saturating_add(48)
    }

    /// Returns the human-readable Japanese category label for [`Self::category_id`].
    #[must_use]
    pub fn category_label(&self) -> &'static str {
        CATEGORIES
            .iter()
            .find(|c| c.id == self.category_id)
            .map_or("その他", |c| c.label)
    }

    /// Returns the human-readable Japanese color label for [`Self::color_id`].
    #[must_use]
    pub fn color_label(&self) -> &'static str {
        let Some(zero_based) = self.color_id.checked_sub(1) else {
            return "その他";
        };
        let idx = usize::try_from(zero_based).unwrap_or(usize::MAX);
        COLORS.get(idx).copied().unwrap_or("その他")
    }

    /// Returns the human-readable Japanese condition label for [`Self::condition_id`].
    #[must_use]
    pub const fn condition_label(&self) -> &'static str {
        match self.condition_id {
            1 => "新品",
            2 => "整備済み",
            3 => "アウトレット",
            _ => "その他",
        }
    }
}

/// Deterministic `SplitMix64` PRNG (portable, zero-`unsafe`, wrapping arithmetic only).
#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        if slice.is_empty() {
            return None;
        }
        let len_u64 = u64::try_from(slice.len()).unwrap_or(1);
        let idx_u64 = self.next_u64().checked_rem(len_u64).unwrap_or(0);
        let idx = usize::try_from(idx_u64).unwrap_or(0);
        slice.get(idx)
    }

    fn next_range_u32(&mut self, lo: u32, hi_inclusive: u32) -> u32 {
        let span = u64::from(hi_inclusive.saturating_sub(lo)).saturating_add(1);
        let rem = self.next_u64().checked_rem(span).unwrap_or(0);
        let offset = u32::try_from(rem).unwrap_or(0);
        lo.saturating_add(offset)
    }

    fn next_unit_f32(&mut self) -> f32 {
        // Use top 24 bits for exact IEEE-754 f32 precision in [0.0, 1.0).
        let bits = (self.next_u64() >> 40) as u32;
        #[expect(
            clippy::cast_precision_loss,
            reason = "bits is masked to 24 bits (< 2^24), which fits losslessly in f32 mantissa"
        )]
        let num = bits as f32;
        num / 16_777_216.0_f32
    }
}

struct BrandSpec {
    id: u32,
    name: &'static str,
}

struct CategorySpec {
    id: u32,
    label: &'static str,
    nouns: &'static [&'static str],
    adjectives: &'static [&'static str],
    models: &'static [&'static str],
    price_min: u32,
    price_max: u32,
}

const BRANDS: &[BrandSpec] = &[
    BrandSpec {
        id: 1,
        name: "ハリオ HARIO",
    },
    BrandSpec {
        id: 2,
        name: "ソニー Sony",
    },
    BrandSpec {
        id: 3,
        name: "アップル Apple",
    },
    BrandSpec {
        id: 4,
        name: "土屋鞄",
    },
    BrandSpec {
        id: 5,
        name: "バーミキュラ Vermicular",
    },
    BrandSpec {
        id: 6,
        name: "木曽工芸",
    },
    BrandSpec {
        id: 7,
        name: "スノーピーク Snow Peak",
    },
    BrandSpec {
        id: 8,
        name: "パナソニック Panasonic",
    },
    BrandSpec {
        id: 9,
        name: "無印良品 MUJI",
    },
    BrandSpec {
        id: 10,
        name: "ニトリ NITORI",
    },
    BrandSpec {
        id: 11,
        name: "バルミューダ BALMUDA",
    },
    BrandSpec {
        id: 12,
        name: "アンカー Anker",
    },
    BrandSpec {
        id: 13,
        name: "キヤノン Canon",
    },
    BrandSpec {
        id: 14,
        name: "アシックス ASICS",
    },
    BrandSpec {
        id: 15,
        name: "モンベル mont-bell",
    },
    BrandSpec {
        id: 16,
        name: "象印 ZOJIRUSHI",
    },
    BrandSpec {
        id: 17,
        name: "タイガー TIGER",
    },
    BrandSpec {
        id: 18,
        name: "ロジクール Logicool",
    },
    BrandSpec {
        id: 19,
        name: "コールマン Coleman",
    },
    BrandSpec {
        id: 20,
        name: "ポーター PORTER",
    },
];

const CATEGORIES: &[CategorySpec] = &[
    CategorySpec {
        id: 10,
        label: "キッチン・食器",
        nouns: &[
            "陶器 マグカップ",
            "耐熱 まぐかっぷ",
            "ホーロー鍋",
            "鉄 鍋",
            "土鍋",
            "すし桶",
            "コーヒーミル",
            "ステンレス タンブラー",
            "ドリップ ケトル",
        ],
        adjectives: &[
            "日本製",
            "IH対応",
            "食洗機対応",
            "電子レンジ対応",
            "軽量",
            "大容量",
            "保温",
        ],
        models: &["KT-240", "MG-350", "HM-24", "DR-600", "TB-500"],
        price_min: 600,
        price_max: 35_000,
    },
    CategorySpec {
        id: 20,
        label: "オーディオ・家電",
        nouns: &[
            "ワイヤレス ヘッドホン",
            "Bluetooth イヤホン",
            "スマート スピーカー",
            "電気ケトル",
            "空気清浄機",
            "ロボット掃除機",
        ],
        adjectives: &[
            "ノイズキャンセリング",
            "ハイレゾ対応",
            "防水 IPX7",
            "急速充電",
            "静音設計",
            "省エネ",
        ],
        models: &["WH-1000XM5", "WF-1000XM5", "SRS-XB43", "AK-3900", "PM-800"],
        price_min: 3_500,
        price_max: 95_000,
    },
    CategorySpec {
        id: 30,
        label: "PC・周辺機器",
        nouns: &[
            "MacBook Pro ノートパソコン",
            "メカニカル キーボード",
            "ワイヤレス マウス",
            "USB-C ハブ",
            "4K モニター",
            "外付け SSD",
        ],
        adjectives: &[
            "高速転送",
            "薄型軽量",
            "日本語配列",
            "16GB 512GB",
            "静音スイッチ",
            "PD 100W対応",
        ],
        models: &["M3-PRO-14", "MX-MASTER3S", "RTX-4090", "NVME-2TB", "KB-870"],
        price_min: 2_800,
        price_max: 298_000,
    },
    CategorySpec {
        id: 40,
        label: "ファッション・革小物",
        nouns: &[
            "本革長財布",
            "二つ折り 財布",
            "レザー トートバッグ",
            "撥水 リュック",
            "ランニング シューズ",
            "腕時計",
        ],
        adjectives: &[
            "イタリアンレザー",
            "メンズ",
            "レディース",
            "ユニセックス",
            "大容量",
            "軽量設計",
            "撥水加工",
        ],
        models: &["WL-01", "BG-204", "SH-270", "WT-5500", "LT-88"],
        price_min: 2_500,
        price_max: 68_000,
    },
    CategorySpec {
        id: 50,
        label: "アウトドア・キャンプ",
        nouns: &[
            "チタン マグカップ",
            "ドーム テント",
            "折りたたみ チェア",
            "LED ランタン",
            "寝袋 シュラフ",
            "焚き火台",
        ],
        adjectives: &[
            "超軽量",
            "コンパクト収納",
            "防水仕様",
            "ソロキャンプ向け",
            "ファミリー向け",
            "高耐久",
        ],
        models: &["SP-450", "CM-200", "MB-800", "TR-320", "LN-1000"],
        price_min: 1_500,
        price_max: 120_000,
    },
];

const COLORS: &[&str] = &[
    "ブラック",
    "ホワイト",
    "ネイビー",
    "シルバー",
    "ベージュ",
    "オリーブ",
    "ブラウン",
    "レッド",
];

const DESCRIPTION_TEMPLATES: &[&str] = &[
    "毎日の暮らしを快適にする定番モデル。耐久性に優れた素材を採用し、自宅でもオフィスでも長く愛用いただけます。ギフト包装・保証書付き。",
    "細部までこだわった設計で使いやすさとデザイン性を両立。コンパクトながら十分な性能を備え、初心者から上級者まで幅広くおすすめです。",
    "最新の製造技術により軽量化と高耐久を実現しました。お手入れも簡単で、日常使いからアウトドア・旅行まで幅広いシーンで活躍します。",
    "人気のロングセラーシリーズから登場したアップデート版。使い勝手を向上させた改良ボディと安心の国内サポート体制で初めての方にも最適です。",
];

/// Streaming iterator yielding deterministic [`SyntheticItem`]s in O(1) memory.
#[derive(Debug, Clone)]
pub struct SyntheticCatalogIter {
    rng: SplitMix64,
    next_id: u32,
    total: u32,
}

impl SyntheticCatalogIter {
    /// Creates a new deterministic catalog iterator for `preset` and `seed`.
    #[must_use]
    pub const fn new(preset: CatalogPreset, seed: u64) -> Self {
        Self {
            rng: SplitMix64::new(seed),
            next_id: 0,
            total: preset.doc_count(),
        }
    }

    /// Creates a new iterator using [`DEFAULT_SEED`].
    #[must_use]
    pub const fn with_default_seed(preset: CatalogPreset) -> Self {
        Self::new(preset, DEFAULT_SEED)
    }

    fn generate_procedural(&mut self, doc_id: u32) -> SyntheticItem {
        let Some(cat) = self.rng.pick(CATEGORIES).or_else(|| CATEGORIES.first()) else {
            return fallback_item(doc_id);
        };
        let Some(brand) = self.rng.pick(BRANDS).or_else(|| BRANDS.first()) else {
            return fallback_item(doc_id);
        };
        let noun = self.rng.pick(cat.nouns).copied().unwrap_or("マグカップ");
        let adj = self.rng.pick(cat.adjectives).copied().unwrap_or("日本製");
        let model = self.rng.pick(cat.models).copied().unwrap_or("SLT-100");
        let color_idx = self.rng.next_range_u32(0, 7);
        let color_name = COLORS
            .get(usize::try_from(color_idx).unwrap_or(0))
            .copied()
            .unwrap_or("ブラック");
        let desc_tpl = self
            .rng
            .pick(DESCRIPTION_TEMPLATES)
            .copied()
            .unwrap_or("定番モデル。");

        let revision = self.rng.next_range_u32(1, 99);
        let price_raw = self.rng.next_range_u32(cat.price_min, cat.price_max);
        // Round price to nearest 100 yen for realistic EC pricing.
        let price_yen = i64::from(price_raw / 100).saturating_mul(100).max(300);

        // Power-law-like sales distribution: many low-volume items, few bestsellers.
        let u = self.rng.next_unit_f32();
        let sales_30d = (u * u * u * 1500.0_f32).round();
        let freshness = (self.rng.next_unit_f32() * 100.0_f32).round() / 100.0_f32;
        let rating_x10 = self.rng.next_range_u32(30, 50);
        let condition_id = match self.rng.next_range_u32(0, 19) {
            0..=16 => 1,
            17..=18 => 2,
            _ => 3,
        };

        let title = format!("{adj} {noun} {model} {color_name} (Rev.{revision})");
        let description = format!(
            "{} {} カテゴリ:{} 型番:{} Lot:{} カラー:{}。{}",
            brand.name, noun, cat.label, model, revision, color_name, desc_tpl
        );

        SyntheticItem {
            doc_id: DocId(doc_id),
            external_id: EXTERNAL_ID_BASE.saturating_add(i64::from(doc_id)),
            title,
            brand_name: brand.name.to_owned(),
            description,
            category_id: cat.id,
            brand_id: brand.id,
            color_id: color_idx.saturating_add(1),
            condition_id,
            price_yen,
            sales_30d,
            freshness,
            rating_x10,
        }
    }
}

/// Fallback item used only if static tables were ever empty (unreachable in practice).
fn fallback_item(doc_id: u32) -> SyntheticItem {
    SyntheticItem {
        doc_id: DocId(doc_id),
        external_id: EXTERNAL_ID_BASE.saturating_add(i64::from(doc_id)),
        title: "定番 マグカップ".to_owned(),
        brand_name: "ハリオ HARIO".to_owned(),
        description: "定番モデル。".to_owned(),
        category_id: 10,
        brand_id: 1,
        color_id: 1,
        condition_id: 1,
        price_yen: 1_500,
        sales_30d: 10.0,
        freshness: 0.5,
        rating_x10: 40,
    }
}

struct ShowcaseSpec {
    title: &'static str,
    brand_name: &'static str,
    description: &'static str,
    category_id: u32,
    brand_id: u32,
    color_id: u32,
    price_yen: i64,
    sales_30d: f32,
    freshness: f32,
    rating_x10: u32,
}

const SHOWCASE_SPECS: &[ShowcaseSpec] = &[
    ShowcaseSpec {
        title: "美濃焼 陶器 マグカップ 300ml 日本製",
        brand_name: "ハリオ HARIO",
        description: "温かみのある陶器製マグカップ。電子レンジ・食洗機対応で毎日のコーヒーや紅茶に最適です。ギフトにも人気の定番食器。",
        category_id: 10,
        brand_id: 1,
        color_id: 2,
        price_yen: 1_800,
        sales_30d: 420.0,
        freshness: 0.92,
        rating_x10: 47,
    },
    ShowcaseSpec {
        title: "耐熱 ガラス まぐかっぷ 350ml 陶器コースター付",
        brand_name: "ハリオ HARIO",
        description: "透明感のある耐熱ガラス製のまぐかっぷ。ホットもアイスも楽しめ、付属の陶器コースターでデスクでも安心です。",
        category_id: 10,
        brand_id: 1,
        color_id: 4,
        price_yen: 2_200,
        sales_30d: 310.0,
        freshness: 0.88,
        rating_x10: 46,
    },
    ShowcaseSpec {
        title: "ソニー WH-1000XM5 ワイヤレス ヘッドホン ノイズキャンセリング",
        brand_name: "ソニー Sony",
        description: "業界最高クラスのノイズキャンセリング性能を備えたフラッグシップモデル WH-1000XM5。マルチポイント接続・ハイレゾLDAC対応。",
        category_id: 20,
        brand_id: 2,
        color_id: 1,
        price_yen: 49_800,
        sales_30d: 980.0,
        freshness: 0.95,
        rating_x10: 49,
    },
    ShowcaseSpec {
        title: "Apple MacBook Pro 14 M3 ノートパソコン 16GB 512GB",
        brand_name: "アップル Apple",
        description: "M3チップ搭載の14インチ MacBook Pro。Liquid Retina XDRディスプレイと長時間バッテリーで開発・クリエイティブ作業を高速化。",
        category_id: 30,
        brand_id: 3,
        color_id: 4,
        price_yen: 248_000,
        sales_30d: 640.0,
        freshness: 0.98,
        rating_x10: 49,
    },
    ShowcaseSpec {
        title: "イタリアンレザー 本革長財布 二つ折り メンズ",
        brand_name: "土屋鞄",
        description: "使い込むほどに艶が増す上質な本革長財布。カード収納12枚・小銭入れ付きでビジネスにもカジュアルにも調和します。",
        category_id: 40,
        brand_id: 4,
        color_id: 7,
        price_yen: 24_500,
        sales_30d: 280.0,
        freshness: 0.85,
        rating_x10: 48,
    },
    ShowcaseSpec {
        title: "無水調理 ホーロー鍋 24cm IH対応 両手 鍋",
        brand_name: "バーミキュラ Vermicular",
        description: "高い密閉性で素材の旨みを引き出す日本製ホーロー鍋。IH・ガス火両対応で煮込み料理から炊飯まで万能にこなします。",
        category_id: 10,
        brand_id: 5,
        color_id: 1,
        price_yen: 29_800,
        sales_30d: 510.0,
        freshness: 0.90,
        rating_x10: 48,
    },
    ShowcaseSpec {
        title: "天然木 すし桶 33cm 飯台 寿司 日本製",
        brand_name: "木曽工芸",
        description: "余分な水分を吸収し美味しい酢飯を作る天然木製のすし桶。手巻き寿司やちらし寿司のパーティーにぴったりです。",
        category_id: 10,
        brand_id: 6,
        color_id: 5,
        price_yen: 6_800,
        sales_30d: 145.0,
        freshness: 0.78,
        rating_x10: 45,
    },
    ShowcaseSpec {
        title: "スノーピーク チタン マグカップ 450ml アウトドア",
        brand_name: "スノーピーク Snow Peak",
        description: "超軽量で丈夫なチタニウム製マグカップ。折りたたみハンドル付きでソロキャンプや登山でのコーヒータイムに最適です。",
        category_id: 50,
        brand_id: 7,
        color_id: 4,
        price_yen: 3_520,
        sales_30d: 760.0,
        freshness: 0.91,
        rating_x10: 48,
    },
];

/// Curated showcase items placed at `doc_id` 0..8 so Golden Query Suite assertions are
/// deterministic and present in both 10K and 1M presets.
fn showcase_item(doc_id: u32) -> Option<SyntheticItem> {
    let idx = usize::try_from(doc_id).ok()?;
    let spec = SHOWCASE_SPECS.get(idx)?;
    Some(SyntheticItem {
        doc_id: DocId(doc_id),
        external_id: EXTERNAL_ID_BASE.saturating_add(i64::from(doc_id)),
        title: spec.title.to_owned(),
        brand_name: spec.brand_name.to_owned(),
        description: spec.description.to_owned(),
        category_id: spec.category_id,
        brand_id: spec.brand_id,
        color_id: spec.color_id,
        condition_id: 1,
        price_yen: spec.price_yen,
        sales_30d: spec.sales_30d,
        freshness: spec.freshness,
        rating_x10: spec.rating_x10,
    })
}

impl Iterator for SyntheticCatalogIter {
    type Item = SyntheticItem;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_id >= self.total {
            return None;
        }
        let doc_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        if let Some(item) = showcase_item(doc_id) {
            // Advance RNG deterministically even for showcase slots so stream progression is uniform.
            let _ = self.rng.next_u64();
            return Some(item);
        }

        Some(self.generate_procedural(doc_id))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::try_from(self.total.saturating_sub(self.next_id)).unwrap_or(0);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for SyntheticCatalogIter {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_is_deterministic_for_10k() {
        let a: Vec<SyntheticItem> =
            SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();
        let b: Vec<SyntheticItem> =
            SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();

        assert_eq!(a.len(), 10_000);
        assert_eq!(a, b);
    }

    #[test]
    fn generator_streams_1m_in_constant_memory() {
        let mut count = 0_u32;
        let mut total_bytes = 0_u64;
        for item in SyntheticCatalogIter::with_default_seed(CatalogPreset::Medium1m) {
            count = count.saturating_add(1);
            total_bytes =
                total_bytes.saturating_add(u64::try_from(item.approx_byte_len()).unwrap_or(0));
        }
        assert_eq!(count, 1_000_000);
        let avg_bytes = total_bytes / u64::from(count);
        assert!(
            (200..=1_200).contains(&avg_bytes),
            "unexpected average byte size: {avg_bytes}"
        );
    }

    #[test]
    fn parses_presets() {
        assert_eq!(
            CatalogPreset::parse("10k").unwrap(),
            CatalogPreset::Small10k
        );
        assert_eq!(CatalogPreset::parse("1M").unwrap(), CatalogPreset::Medium1m);
        assert_eq!(
            CatalogPreset::parse("250").unwrap(),
            CatalogPreset::Custom(250)
        );
        assert!(CatalogPreset::parse("0").is_err());
        assert!(CatalogPreset::parse("invalid").is_err());
    }
}
