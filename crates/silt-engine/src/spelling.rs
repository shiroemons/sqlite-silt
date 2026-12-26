#![forbid(unsafe_code)]
//! Words that are written with other characters in one place than in another.
//!
//! Documents are indexed with a second spelling of these words along with their own:
//!
//! | Document | Also indexed as |
//! | :--- | :--- |
//! | Old form of a kanji (`渡邊`) | New form (`渡辺`) |
//! | Number next to kanji (`第2章`) | Kanji numerals (`第二章`) |
//! | Kana between the kanji of a word (`取り扱い`) | Only the kanji (`取扱`) |
//! | Initials with periods (`U.S.B.`) | One word (`usb`) |
//! | Katakana next to hiragana (`とペン`) | Only the katakana (`ぺん`) |
//!
//! A query word finds the second spelling like any other term. If the query has the first one, except for the
//! last row, it is looked
//! up in the second one as well, which also finds the documents that only have that.

use std::ops::Range;
use std::sync::LazyLock;

use crate::spacing::JoinedWords;
use crate::text::{CharClass, QueryTokenSpec, Run, class_of_run, fold_katakana_to_hiragana};

/// Old and other rare forms of kanji, each followed by the usual one.
///
/// The first part is `kJapaneseNewVariant` of the Unicode Han Database without the compatibility
/// ideographs, which NFKC replaces. The second part has forms that are common in names (`髙`, `濵`) and in
/// print (`鷗`, `醬`).
const RARE_FORMS: &str = "\
    乘乗 亂乱 亞亜 佛仏 來来 倂併 假仮 傳伝 僞偽 價価 儉倹 兒児 兩両 剩剰 劍剣 劑剤 \
    勞労 勳勲 勵励 勸勧 區区 卷巻 卽即 參参 單単 嚴厳 囑嘱 圈圏 國国 圍囲 圓円 圖図 \
    團団 增増 墮堕 壓圧 壘塁 壞壊 壤壌 壯壮 壹壱 壽寿 奧奥 奬奨 孃嬢 學学 寢寝 實実 \
    寫写 寬寛 寶宝 將将 專専 對対 屆届 屬属 峽峡 嶽岳 巢巣 帶帯 廢廃 廣広 廳庁 彈弾 \
    彌弥 徑径 從従 徵徴 德徳 恆恒 惠恵 惡悪 惱悩 愼慎 慘惨 應応 懷懐 戀恋 戰戦 戲戯 \
    戾戻 拂払 拔抜 拜拝 挾挟 插挿 揭掲 搖揺 搜捜 擇択 擊撃 擔担 據拠 擧挙 擴拡 攝摂 \
    收収 效効 敍叙 敕勅 數数 斷断 晚晩 晝昼 曆暦 曉暁 曾曽 會会 條条 棧桟 榮栄 槪概 \
    樂楽 樓楼 樞枢 樣様 橫横 檢検 櫻桜 權権 歐欧 歡歓 步歩 歷歴 歸帰 殘残 殼殻 毆殴 \
    每毎 氣気 涉渉 淚涙 淨浄 淺浅 渴渇 溪渓 溫温 滯滞 滿満 潛潜 澁渋 澤沢 濕湿 濟済 \
    濱浜 瀧滝 瀨瀬 灣湾 燈灯 燒焼 營営 爐炉 爭争 爲為 犧犠 狀状 狹狭 獨独 獵猟 獸獣 \
    獻献 瓣弁 甁瓶 畫画 當当 疊畳 瘦痩 癡痴 發発 盜盗 盡尽 眞真 硏研 碎砕 祕秘 禪禅 \
    禮礼 稱称 稻稲 穗穂 穩穏 竊窃 竝並 粹粋 絲糸 經経 綠緑 緖緒 緣縁 縣県 縱縦 總総 \
    繩縄 繪絵 繼継 續続 纖繊 缺欠 罐缶 聲声 聽聴 肅粛 腦脳 膽胆 臟臓 臺台 與与 舊旧 \
    艷艶 莊荘 莖茎 萬万 薰薫 藏蔵 藝芸 藥薬 處処 虛虚 號号 螢蛍 蟲虫 蠶蚕 蠻蛮 衞衛 \
    裝装 襃褒 覺覚 覽覧 觀観 觸触 謠謡 證証 譯訳 譽誉 讀読 變変 讓譲 豐豊 豫予 貳弐 \
    賣売 賴頼 贊賛 踐践 輕軽 轉転 辨弁 辭辞 辯弁 遞逓 遲遅 邊辺 郞郎 鄕郷 醉酔 醫医 \
    釀醸 釋釈 錄録 錢銭 鍊錬 鎭鎮 鐵鉄 鑄鋳 鑛鉱 關関 陷陥 隨随 險険 隱隠 雙双 雜雑 \
    霸覇 靈霊 靜静 顯顕 飜翻 餘余 餠餅 騷騒 驅駆 驗験 驛駅 髓髄 體体 髮髪 鬭闘 鷄鶏 \
    鹽塩 麥麦 麵麺 黃黄 黑黒 默黙 點点 黨党 齊斉 齋斎 齒歯 齡齢 龍竜 龜亀 \
    \
    髙高 﨑崎 邉辺 濵浜 嶋島 嶌島 冨富 峯峰 埜野 薗園 舘館 桒桑 栁柳 渕淵 槇槙 遙遥 \
    檜桧 堯尭 瑤瑶 祿禄 穐秋 圀国 戶戸 靑青 淸清 內内 吳呉 彥彦 顏顔 敎教 說説 稅税 \
    銳鋭 閱閲 脫脱 悅悦 產産 絕絶 飮飲 鷗鴎 醬醤 搔掻 蠟蝋 剝剥 頰頬 繫繋 蟬蝉 簞箪 \
    繡繍 軀躯 禱祷 麴麹 嚙噛 焰焔 鰺鯵 塡填 頸頚 萊莱 鹼鹸 濤涛 壺壷 凉涼 萠萌 礒磯 \
    曻昇 靏鶴 鵞鵝 篭籠 竃竈";

/// [`RARE_FORMS`] in ascending order.
static USUAL_FORMS: LazyLock<Vec<(char, char)>> = LazyLock::new(|| {
    let pairs = RARE_FORMS.split_whitespace();
    let mut forms: Vec<(char, char)> = pairs
        .filter_map(|pair| {
            let mut chars = pair.chars();
            chars.next().zip(chars.next())
        })
        .collect();
    forms.sort_unstable();
    forms
});

/// Hiragana that link the kanji of a word, such as `り` in `取り扱い`.
///
/// Those that are particles more often than not are missing: `山の上` is not `山上`.
const LINKING_KANA: &str = "いきぎしじちびみりえけげせぜてねべめれっ";

/// Kanji that count something, behind which `け` belongs to a counter (`一ケ月`).
const NUMERALS: &str = "一二三四五六七八九十百千万数何幾";

/// Most query words that are another spelling of one word (`取`, `り`, `扱`, `い`).
const MAX_RESPELLED_WORDS: usize = 4;

/// Most letters of the initials that a query can have with separators.
const MAX_INITIALS: usize = 8;

/// Returns the usual form of a kanji, which is `ch` itself for nearly all of them.
fn usual_form(ch: char) -> char {
    let forms = &*USUAL_FORMS;
    let found = forms.binary_search_by_key(&ch, |&(rare, _)| rare);
    let found = found.ok().and_then(|idx| forms.get(idx));
    found.map_or(ch, |&(_, usual)| usual)
}

/// Returns `number` as a kanji numeral if it has one or two digits and neither is a leading zero.
fn kanji_numeral(number: &[char]) -> Option<String> {
    /// Kanji of the digits from 1 on. The one in the tens is left out: `12` is `十二`.
    const DIGITS: [&str; 10] = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    let digit = |ch: &char| usize::try_from(ch.to_digit(10)?).ok();
    let (tens, ones) = match number {
        [ones] => (0, digit(ones)?),
        [tens, ones] if *tens != '0' => (digit(tens)?, digit(ones)?),
        _ => return None,
    };
    let (many, ten) = match tens {
        0 => ("", ""),
        1 => ("", "十"),
        _ => (*DIGITS.get(tens)?, "十"),
    };
    let numeral = [many, ten, *DIGITS.get(ones)?].concat();
    (!numeral.is_empty()).then_some(numeral)
}

fn is_linking_kana(ch: char) -> bool {
    LINKING_KANA.contains(ch)
}

/// Returns whether `kana` can end a word whose kanji are written without them elsewhere (`い` in `取り扱い`,
/// `わせ` in `問い合わせ`, `もり` in `見積もり`).
fn is_word_ending(kana: &[char]) -> bool {
    match kana {
        [last] => is_linking_kana(*last),
        // Others are words of their own more often than not (`わけ`, `もち`).
        ['わ', 'せ' | 'り'] | ['も', 'り'] => true,
        _ => false,
    }
}

/// A character of a [`Spelling`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpelledChar {
    ch: char,
    /// The characters of the text that it stands for.
    stands_for: Range<usize>,
    /// The run of the text that has the character as well, or none if it only is in the spelling.
    run: Option<usize>,
}

/// Another spelling of a part of a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spelling {
    pub(crate) class: CharClass,
    /// The last run that it stands for, whose position it has. Words behind it thus follow it.
    pub(crate) last_run: usize,
    chars: Vec<SpelledChar>,
}

impl Spelling {
    pub(crate) fn text(&self) -> String {
        self.chars.iter().map(|spelled| spelled.ch).collect()
    }

    /// Returns which characters of the text those of the spelling stand for.
    pub(crate) fn sources(&self) -> impl Iterator<Item = &Range<usize>> {
        self.chars.iter().map(|spelled| &spelled.stands_for)
    }

    /// Returns the 2-grams of three or more kanji, without those that the text itself has.
    pub(crate) fn pairs(&self) -> impl Iterator<Item = [char; 2]> {
        let has_pairs = self.class == CharClass::Kanji && self.chars.len() >= 3;
        let chars = if has_pairs {
            self.chars.as_slice()
        } else {
            &[]
        };
        chars.windows(2).filter_map(|pair| match pair {
            [first, second] if first.run.is_none() || first.run != second.run => {
                Some([first.ch, second.ch])
            }
            _ => None,
        })
    }

    /// Returns whether `token` is the spelling or one of its [`pairs`](Self::pairs).
    pub(crate) fn yields_token(&self, token: &str) -> bool {
        let chars = self.chars.iter().map(|spelled| spelled.ch);
        chars.eq(token.chars()) || self.pairs().any(|pair| pair.into_iter().eq(token.chars()))
    }
}

/// Returns the other spellings of the words in a text, in the order of their positions. The text is
/// normalized except for its katakana.
pub(crate) fn other_spellings(chars: &[char], runs: &[Run]) -> Vec<Spelling> {
    let text = Text { chars, runs };
    let mut found = Vec::new();
    // Runs before these belong to a word that has been looked at.
    let (mut next_kanji, mut next_initial) = (0_usize, 0_usize);
    for (idx, run) in runs.iter().enumerate() {
        match run.class {
            CharClass::Hiragana => text.push_katakana_words(idx, &mut found),
            CharClass::AsciiAlnum => {
                if idx >= next_initial
                    && let Some(initials) = text.initials(idx)
                {
                    next_initial = initials.last_run.saturating_add(1);
                    found.push(initials);
                }
                found.extend(text.number(idx));
            }
            CharClass::Kanji if idx >= next_kanji => {
                if let Some(word) = text.kanji_word(idx) {
                    next_kanji = word.last_run.saturating_add(1);
                    found.push(word);
                }
            }
            CharClass::Kanji | CharClass::OtherAlnum | CharClass::Delimiter => {}
        }
    }
    found.sort_by_key(|spelling| spelling.last_run);
    found
}

#[derive(Clone, Copy)]
struct Text<'t> {
    chars: &'t [char],
    runs: &'t [Run],
}

impl<'t> Text<'t> {
    fn chars_of(self, idx: usize) -> &'t [char] {
        let run = self.runs.get(idx);
        run.and_then(|run| self.chars.get(run.chars.clone()))
            .unwrap_or_default()
    }

    /// Returns the characters between a run and the one behind it.
    fn separator_behind(self, idx: usize) -> Option<&'t [char]> {
        let end = self.runs.get(idx)?.chars.end;
        let start = self.runs.get(idx.checked_add(1)?)?.chars.start;
        self.chars.get(end..start)
    }

    /// Returns the run directly behind another one if it is of `class`.
    fn joined_behind(self, idx: usize, class: CharClass) -> Option<usize> {
        let behind = idx.checked_add(1)?;
        let is_joined = self.separator_behind(idx)?.is_empty();
        (is_joined && self.runs.get(behind)?.class == class).then_some(behind)
    }

    /// Returns the run directly before another one if it is of `class`.
    fn joined_before(self, idx: usize, class: CharClass) -> Option<usize> {
        let before = idx.checked_sub(1)?;
        let is_joined = self.separator_behind(before)?.is_empty();
        (is_joined && self.runs.get(before)?.class == class).then_some(before)
    }

    /// Appends the words in katakana that a run of kana has besides hiragana.
    fn push_katakana_words(self, idx: usize, found: &mut Vec<Spelling>) {
        let Some(run) = self.runs.get(idx) else {
            return;
        };
        let is_katakana = |ch: char| matches!(ch, '\u{30A1}'..='\u{30FA}');
        let chars = self.chars_of(idx);
        let has_hiragana = chars.iter().any(|&ch| !is_katakana(ch) && ch != 'ー');
        if !has_hiragana || !chars.iter().copied().any(is_katakana) {
            return;
        }
        // A long vowel mark belongs to what is before it.
        let mut belongs_to_word = false;
        let by_script = (run.chars.start..).zip(chars).map(|(at, &ch)| {
            if ch != 'ー' {
                belongs_to_word = is_katakana(ch);
            }
            (belongs_to_word, at, ch)
        });
        let by_script: Vec<(bool, usize, char)> = by_script.collect();
        for word in by_script.chunk_by(|before, behind| before.0 == behind.0) {
            if word.len() < 2 || !word.iter().all(|&(belongs_to_word, _, _)| belongs_to_word) {
                continue;
            }
            let chars = word.iter().map(|&(_, at, ch)| SpelledChar {
                ch: fold_katakana_to_hiragana(ch),
                stands_for: at..at.saturating_add(1),
                run: Some(idx),
            });
            found.push(Spelling {
                class: CharClass::Hiragana,
                last_run: idx,
                chars: chars.collect(),
            });
        }
    }

    /// Returns single letters with nothing but a period in between as one word.
    fn initials(self, first: usize) -> Option<Spelling> {
        let is_initial = |idx: usize| matches!(self.chars_of(idx), [ch] if ch.is_ascii_lowercase());
        if !is_initial(first) {
            return None;
        }
        let mut last = first;
        while self.separator_behind(last) == Some(&['.']) && is_initial(last.saturating_add(1)) {
            last = last.saturating_add(1);
        }
        if last == first {
            return None;
        }
        let runs = self.runs.get(first..=last)?;
        let chars = runs.iter().filter_map(|run| {
            let start = run.chars.start;
            let ends_with_period = self.chars.get(run.chars.end) == Some(&'.');
            Some(SpelledChar {
                ch: *self.chars.get(start)?,
                stands_for: start..run.chars.end.saturating_add(usize::from(ends_with_period)),
                run: None,
            })
        });
        Some(Spelling {
            class: CharClass::AsciiAlnum,
            last_run: last,
            chars: chars.collect(),
        })
    }

    /// Returns a number together with the kanji next to it, all in kanji.
    ///
    /// Several numbers do not get into the same word. Otherwise nearly every address would be a word of its
    /// own (`三丁目十二番地五号`).
    fn number(self, idx: usize) -> Option<Spelling> {
        let run = self.runs.get(idx)?;
        let numeral = kanji_numeral(self.chars_of(idx))?;
        let before = self.joined_before(idx, CharClass::Kanji);
        let behind = self.joined_behind(idx, CharClass::Kanji);
        if (before.is_none() && behind.is_none()) || self.is_part_of_number(run) {
            return None;
        }
        let kanji = |idx: usize| {
            let mut chars = Vec::new();
            self.push_kanji(idx, &mut chars);
            // `kanji_word` returns the 2-grams of usual forms, so these count as part of the text here.
            for spelled in &mut chars {
                spelled.run = Some(idx);
            }
            chars
        };
        let mut chars = before.map_or_default(kanji);
        chars.extend(numeral.chars().map(|ch| SpelledChar {
            ch,
            stands_for: run.chars.clone(),
            run: None,
        }));
        chars.extend(behind.map_or_default(kanji));
        Some(Spelling {
            class: CharClass::Kanji,
            last_run: behind.unwrap_or(idx),
            chars,
        })
    }

    /// Returns whether digits only are a part of a number with a separator (`1.5倍`, `12,00円`).
    fn is_part_of_number(self, run: &Run) -> bool {
        let is_digit = |idx: Option<usize>| {
            idx.and_then(|idx| self.chars.get(idx))
                .is_some_and(char::is_ascii_digit)
        };
        let is_separator = |idx: Option<usize>| {
            idx.and_then(|idx| self.chars.get(idx))
                .is_some_and(|ch| matches!(ch, '.' | ','))
        };
        let (start, end) = (run.chars.start, run.chars.end);
        (is_separator(start.checked_sub(1)) && is_digit(start.checked_sub(2)))
            || (is_separator(Some(end)) && is_digit(end.checked_add(1)))
    }

    /// Returns the kanji of a word that starts with the run at `first`, in their usual forms and without
    /// the kana in between, or `None` if it is written like that already.
    fn kanji_word(self, first: usize) -> Option<Spelling> {
        let has_rare_form = self.chars_of(first).iter().any(|&ch| usual_form(ch) != ch);
        if !has_rare_form && self.behind_linking_kana(first).is_none() {
            return None;
        }
        let mut chars = Vec::new();
        self.push_kanji(first, &mut chars);
        let mut last = first;
        while let Some(next) = self.behind_linking_kana(last) {
            self.attach_run(next.saturating_sub(1), &mut chars);
            self.push_kanji(next, &mut chars);
            last = next;
        }
        if last != first
            && let Some(ending) = self.joined_behind(last, CharClass::Hiragana)
            && is_word_ending(self.chars_of(ending))
        {
            self.attach_run(ending, &mut chars);
            last = ending;
        }
        Some(Spelling {
            class: CharClass::Kanji,
            last_run: last,
            chars,
        })
    }

    /// Returns the kanji that only a linking kana separates from those of the run at `idx`.
    fn behind_linking_kana(self, idx: usize) -> Option<usize> {
        let kana = self.joined_behind(idx, CharClass::Hiragana)?;
        let next = self.joined_behind(kana, CharClass::Kanji)?;
        let is_linked = matches!(self.chars_of(kana), [ch] if is_linking_kana(*ch));
        let counts = |ch: &char| NUMERALS.contains(*ch);
        (is_linked && !self.chars_of(idx).last().is_some_and(counts)).then_some(next)
    }

    fn push_kanji(self, idx: usize, chars: &mut Vec<SpelledChar>) {
        let Some(run) = self.runs.get(idx) else {
            return;
        };
        for (at, &ch) in run.chars.clone().zip(self.chars_of(idx)) {
            let usual = usual_form(ch);
            chars.push(SpelledChar {
                ch: usual,
                stands_for: at..at.saturating_add(1),
                run: (usual == ch).then_some(idx),
            });
        }
    }

    /// Lets the last of `chars` also stand for the run at `idx`.
    fn attach_run(self, idx: usize, chars: &mut [SpelledChar]) {
        if let (Some(run), Some(last)) = (self.runs.get(idx), chars.last_mut()) {
            last.stands_for.end = run.chars.end;
        }
    }
}

/// Returns the words of the query that contain the one at `position` in the spelling that documents are
/// indexed with, if the query has another one.
pub(crate) fn respelled_words(words: &[QueryTokenSpec], position: usize) -> Vec<JoinedWords> {
    let mut respelled = Vec::new();
    for count in 1..=MAX_INITIALS {
        let first = position.saturating_add(1).saturating_sub(count);
        for start in first..=position {
            let last = start.saturating_add(count).saturating_sub(1);
            let Some(neighbors) = words.get(start..=last) else {
                continue;
            };
            if neighbors.iter().any(|word| word.exact_only) {
                continue;
            }
            let texts: Vec<&str> = neighbors.iter().map(|word| word.text.as_str()).collect();
            // `受付け` is one word, but `東京 もり` is two.
            let is_one_word = neighbors.windows(2).all(|pair| match pair {
                [before, behind] => before.chars.end == behind.chars.start,
                _ => false,
            });
            let text = if is_one_word && count <= MAX_RESPELLED_WORDS {
                respell(&texts)
            } else {
                None
            };
            let text = text.or_else(|| join_initials(&texts));
            let is_other = |text: &String| words.get(position).is_some_and(|w| w.text != *text);
            if let Some(text) = text.filter(is_other) {
                respelled.push(JoinedWords { text, last });
            }
        }
    }
    respelled
}

/// Returns those of `spellings`, which are in the order of their last run, that have it at `run`.
pub(crate) fn spellings_at<T>(spellings: &[T], run: usize, last_run: impl Fn(&T) -> usize) -> &[T] {
    let start = spellings.partition_point(|spelling| last_run(spelling) < run);
    let behind = spellings.get(start..).unwrap_or_default();
    let count = behind.partition_point(|spelling| last_run(spelling) == run);
    behind.get(..count).unwrap_or_default()
}

/// Returns four or more single letters as one word. [`crate::spacing`] joins fewer.
fn join_initials(words: &[&str]) -> Option<String> {
    let is_initial = |word: &&str| matches!(word.as_bytes(), [ch] if ch.is_ascii_lowercase());
    (words.len() > 3 && words.iter().all(is_initial)).then(|| words.concat())
}

/// Returns the spelling that documents have for `words` if these are another one.
fn respell(words: &[&str]) -> Option<String> {
    let is_kanji = |word: &str| class_of_run(word) == Some(CharClass::Kanji);
    let usual = |word: &str| -> String { word.chars().map(usual_form).collect() };
    let numeral = |word: &str| kanji_numeral(&word.chars().collect::<Vec<_>>());
    let links = |before: &str, kana: &str| {
        let mut kana = kana.chars();
        let is_linking = kana.next().is_some_and(is_linking_kana) && kana.next().is_none();
        is_linking && !before.ends_with(|ch| NUMERALS.contains(ch))
    };
    let ends = |kana: &str| is_word_ending(&kana.chars().collect::<Vec<_>>());
    match *words {
        [word] if is_kanji(word) => Some(usual(word)).filter(|usual| usual != word),
        [before, number] if is_kanji(before) && numeral(number).is_some() => {
            Some(usual(before) + &numeral(number)?)
        }
        [number, behind] if is_kanji(behind) => Some(numeral(number)? + &usual(behind)),
        // `受付け`, but not `食べ`: a single kanji says too little about the word.
        [word, ending] if is_kanji(word) && word.chars().count() >= 2 && ends(ending) => {
            Some(usual(word))
        }
        [before, middle, behind] if is_kanji(before) && is_kanji(behind) => {
            if links(before, middle) {
                Some(usual(before) + &usual(behind))
            } else {
                Some(usual(before) + &numeral(middle)? + &usual(behind))
            }
        }
        [before, middle, behind, ending]
            if is_kanji(before) && is_kanji(behind) && links(before, middle) && ends(ending) =>
        {
            Some(usual(before) + &usual(behind))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::text::{
        is_kanji_char, normalize_text, plain_query_tokens, tokenize_document,
        tokenize_document_field, tokenize_query,
    };

    #[test]
    fn rare_forms_lead_to_a_usual_one_in_a_single_step() {
        let forms = &*USUAL_FORMS;
        assert_eq!(forms.len(), RARE_FORMS.split_whitespace().count());
        let rare: BTreeSet<char> = forms.iter().map(|&(rare, _)| rare).collect();
        assert_eq!(rare.len(), forms.len(), "a form is listed twice");
        for &(rare_form, usual) in forms {
            assert!(!rare.contains(&usual), "{usual} is not the usual form");
            for ch in [rare_form, usual] {
                assert!(is_kanji_char(ch), "{ch}");
                // Forms that NFKC replaces never get here.
                assert_eq!(normalize_text(&ch.to_string()), ch.to_string());
            }
        }
        assert_eq!(usual_form('邊'), '辺');
        assert_eq!(usual_form('辺'), '辺');
    }

    #[test]
    fn numbers_of_one_or_two_digits_have_a_kanji_numeral() {
        let numeral = |number: &str| kanji_numeral(&number.chars().collect::<Vec<_>>());
        for (number, expected) in [
            ("1", "一"),
            ("9", "九"),
            ("10", "十"),
            ("12", "十二"),
            ("20", "二十"),
            ("99", "九十九"),
        ] {
            assert_eq!(numeral(number).as_deref(), Some(expected), "{number}");
        }
        for number in ["", "0", "00", "07", "100", "2024", "3d", "x"] {
            assert_eq!(numeral(number), None, "{number}");
        }
    }

    /// Tokens that `text` has only because of other spellings.
    fn added(text: &str) -> Vec<String> {
        let own: BTreeSet<String> = own_tokens(text).into_iter().collect();
        let tokens = tokenize_document(text).into_iter();
        tokens.filter(|token| !own.contains(token)).collect()
    }

    /// Words and the 2-grams of those in kanji, straight from the definition of the tokenizer.
    fn own_tokens(text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        for word in text
            .split('\u{1E}')
            .flat_map(|text| tokenize_query(&normalize_text(text)))
        {
            let chars: Vec<char> = word.chars().collect();
            if chars.len() >= 3 && chars.iter().all(|&ch| is_kanji_char(ch)) {
                tokens.extend(chars.windows(2).map(|pair| pair.iter().collect()));
            }
            tokens.push(word);
        }
        tokens
    }

    #[test]
    fn documents_have_the_usual_form_of_kanji() {
        assert_eq!(added("渡邊"), ["渡辺"]);
        assert_eq!(added("老舗の齋藤商店"), ["斎藤商店", "斎藤"]);
        assert_eq!(added("髙﨑"), ["高崎"]);
        assert_eq!(added("渡辺 斉藤 高崎"), Vec::<String>::new());
    }

    #[test]
    fn documents_have_numbers_next_to_kanji_in_kanji() {
        assert_eq!(added("第2 世代"), ["第二"]);
        assert_eq!(added("第１２章"), ["第十二章", "第十", "十二", "二章"]);
        assert_eq!(added("2段"), ["二段"]);
        // Only the number next to the kanji counts, and it has to be a small whole one.
        for text in [
            "2 段",
            "300円",
            "1.5倍",
            "1,500円",
            "第2.5章",
            "ps5",
            "A4判",
        ] {
            assert_eq!(added(text), Vec::<String>::new(), "{text}");
        }
        // Not one word for all of the address.
        assert_eq!(
            added("5丁目12番"),
            ["五丁目", "五丁", "丁目十二番", "目十", "十二", "二番"]
        );
    }

    #[test]
    fn documents_have_words_without_the_kana_that_link_kanji() {
        assert_eq!(
            added("取り扱い説明書"),
            ["取扱説明書", "取扱", "扱説"],
            "the text has the other 2-grams itself"
        );
        assert_eq!(added("問い合わせ"), ["問合"]);
        assert_eq!(added("引き出し 収納"), ["引出"]);
        // Particles, several kana, counters, and what follows a single word.
        for text in [
            "山の上",
            "東京と大阪",
            "食べ",
            "見積もり",
            "一ケ月",
            "三け月",
            "冷たい水",
        ] {
            assert_eq!(added(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn documents_have_initials_as_one_word() {
        assert_eq!(added("U.S.B. ケーブル"), ["usb"]);
        assert_eq!(added("the D.I.Y store"), ["diy"]);
        for text in ["e.g", "a. b.", "A-B-C", "v1.2", "x.", "www.example.com"] {
            let expected: &[&str] = if text == "e.g" { &["eg"] } else { &[] };
            assert_eq!(added(text), expected, "{text}");
        }
    }

    #[test]
    fn documents_have_katakana_words_next_to_hiragana() {
        assert_eq!(added("万年筆とペン"), ["ぺん"]);
        assert_eq!(added("このノートとペンケース"), ["のーと", "ぺんけーす"]);
        assert_eq!(added("お茶のポットー"), ["ぽっとー"]);
        for text in ["ボールペン", "おおきな", "とア", "すごーい", "ペン・ケース"]
        {
            assert_eq!(added(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn other_spellings_do_not_make_a_text_longer() {
        for text in [
            "渡邊 U.S.B. 第2章 取り扱い説明書",
            "万年筆とペン\u{1E}髙島屋",
            "陶器の大皿",
        ] {
            let tokens = tokenize_document_field(text);
            assert_eq!(tokens.length as usize, own_tokens(text).len(), "{text}");
            assert!(tokens.tokens.is_sorted_by_key(|&(_, position)| position));
        }
    }

    fn respelled(query: &str, position: usize) -> Vec<String> {
        let words = plain_query_tokens(query);
        let respelled = respelled_words(&words, position);
        respelled.into_iter().map(|word| word.text).collect()
    }

    #[test]
    fn query_words_are_also_looked_up_as_documents_have_them() {
        assert_eq!(respelled("渡邊", 0), ["渡辺"]);
        assert_eq!(respelled("第2", 0), ["第二"]);
        assert_eq!(respelled("第2", 1), ["第二"]);
        assert_eq!(respelled("第2章", 1), ["第二", "二章", "第二章"]);
        assert_eq!(respelled("取り扱い", 0), ["取扱", "取扱"]);
        // `受付` is a word of the query already, and `け` belongs to it.
        assert_eq!(respelled("受付け", 0), Vec::<String>::new());
        assert_eq!(respelled("受付け", 1), ["受付"]);
        // Words that the query separates are different ones.
        for query in ["東京 もり", "京都 い", "第 2", "取 り 扱"] {
            assert_eq!(respelled(query, 1), Vec::<String>::new(), "{query}");
        }
        assert_eq!(respelled("a b c d", 0), ["abcd"]);
        for query in [
            "渡辺",
            "食べ",
            "山の上",
            "一ケ月",
            "陶器 皿",
            "a b c",
            "macbook",
        ] {
            assert_eq!(respelled(query, 0), Vec::<String>::new(), "{query}");
        }
    }

    /// Whatever a query calls a word, it has to get at the spelling that documents are indexed with.
    #[test]
    fn a_word_finds_itself_in_all_its_spellings() {
        for spellings in [
            ["渡邊", "渡辺", "渡邉"].as_slice(),
            &["齋藤商店", "斎藤商店"],
            &["第2章", "第二章", "第２章"],
            &["12月", "十二月"],
            &["取り扱い", "取扱い", "取扱"],
            &["問い合わせ", "問合せ", "問合わせ", "問合"],
            &["引き出し", "引出し"],
            &["見積もり", "見積り", "見積"],
        ] {
            for document in spellings {
                let tokens: BTreeSet<String> = tokenize_document(document).into_iter().collect();
                for query in spellings {
                    let words = plain_query_tokens(query);
                    let finds = |position: usize, text: &str| {
                        tokens.contains(text)
                            || respelled_words(&words, position)
                                .iter()
                                .any(|word| tokens.contains(&word.text))
                    };
                    let mut positions = words.iter().enumerate();
                    assert!(
                        positions.all(|(position, word)| finds(position, &word.text)),
                        "{query} in {document}"
                    );
                }
            }
        }
    }
}
