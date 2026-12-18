///
/// 按声母分组：b,p,m,f,d,t,n,l,g,k,h,j,q,x,zh,ch,sh,r,z,c,s,y,w + 零声母
/// 汉语拼音合法音节表（不含声调，共 412 个规范音节，405个规范中文音节，11个非规范中文音节）权威参考：中国国家强制性标准 GB 18030-2022
/// 非规范中文音节(4个有标准独立汉字的音节+7个仅方言/口语有对应字，无通用规范汉字的音节)：m,n,ng,dia,tei,num,lo,kei,rua,cei,sei
pub const SYLLABLES: &[&str] = &[
    // 零声母 / 特殊音节
    "a", "ai", "an", "ang", "ao", "e", "ei", "en", "eng", "er", "hm", "hng", "m", "n", "ng", "o",
    "ou", // b
    "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi", "bian", "biao", "bie", "bin",
    "biang", "bing", "bo", "bu", // p
    "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie", "pin",
    "ping", "po", "pou", "pu", // m
    "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie",
    "min", "ming", "miu", "mo", "mou", "mu", // f
    "fa", "fan", "fang", "fei", "fen", "feng", "fo", "fou", "fu", // d
    "da", "dai", "dan", "dang", "dao", "de", "dei", "den", "deng", "di", "dia", "dian", "diao",
    "die", "ding", "diu", "dong", "dou", "du", "duan", "dui", "dun", "duo", // t
    "ta", "tai", "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie", "ting",
    "tong", "tou", "tu", "tuan", "tui", "tun", "tuo", // n
    "na", "nai", "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian", "niang", "niao",
    "nie", "nin", "ning", "niu", "nong", "nou", "nu", "nuan", "nun", "nuo", "nv", "nve",
    // l
    "la", "lai", "lan", "lang", "lao", "le", "lei", "leng", "li", "lia", "lian", "liang", "liao",
    "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan", "lun", "luo", "lv", "lve",
    // g
    "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong", "gou", "gu", "gua",
    "guai", "guan", "guang", "gui", "gun", "guo", // k
    "ka", "kai", "kan", "kang", "kao", "ke", "kei", "ken", "keng", "kong", "kou", "ku", "kua",
    "kuai", "kuan", "kuang", "kui", "kun", "kuo", // h
    "ha", "hai", "han", "hang", "hao", "he", "hei", "hen", "heng", "hong", "hou", "hu", "hua",
    "huai", "huan", "huang", "hui", "hun", "huo", // j
    "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing", "jiong", "jiu", "ju", "juan",
    "jue", "jun", // q
    "qi", "qia", "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan",
    "que", "qun", // x
    "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan",
    "xue", "xun", // zh
    "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi", "zhong", "zhou",
    "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", // ch
    "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong", "chou", "chu",
    "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", // sh
    "sha", "shai", "shan", "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu",
    "shua", "shuai", "shuan", "shuang", "shui", "shun", "shuo", // r
    "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui",
    "run", "ruo", // z
    "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zi", "zong", "zou", "zu",
    "zuan", "zui", "zun", "zuo", // c
    "ca", "cai", "can", "cang", "cao", "ce", "cei", "cen", "ceng", "ci", "cong", "cou", "cu",
    "cuan", "cui", "cun", "cuo", // s
    "sa", "sai", "san", "sang", "sao", "se", "sei", "sen", "seng", "si", "song", "sou", "su",
    "suan", "sui", "sun", "suo", // y
    "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan",
    "yue", "yun", // w
    "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu",
];

/// 音节 Trie 节点
pub struct SyllableTrie {
    children: Vec<Option<Box<SyllableTrie>>>,
    is_word: bool,
}

impl Default for SyllableTrie {
    fn default() -> Self {
        Self::new()
    }
}

impl SyllableTrie {
    pub fn new() -> Self {
        Self {
            children: (0..26).map(|_| None).collect(),
            is_word: false,
        }
    }

    pub fn insert(&mut self, s: &str) {
        let mut node = self;
        for &b in s.as_bytes() {
            let idx = (b - b'a') as usize;
            if idx >= 26 {
                continue;
            }
            if node.children[idx].is_none() {
                node.children[idx] = Some(Box::new(SyllableTrie::new()));
            }
            node = node.children[idx].as_mut().unwrap();
        }
        node.is_word = true;
    }

    /// 从 pos 开始找出所有合法音节末尾位置
    pub fn find_syllables(&self, input: &[u8], pos: usize) -> Vec<usize> {
        let mut results = Vec::new();
        let mut node = self;
        for i in pos..input.len() {
            let b = input[i];
            if !b.is_ascii_lowercase() {
                break;
            }
            let idx = (b - b'a') as usize;
            match &node.children[idx] {
                Some(child) => {
                    node = child;
                    if node.is_word {
                        results.push(i + 1);
                    }
                }
                None => break,
            }
        }
        results
    }

    /// `find_syllables` 的无分配版本：末尾位置升序写入 `out`，返回个数。
    pub fn syllable_ends(
        &self,
        input: &[u8],
        pos: usize,
        out: &mut [usize; MAX_SYLLABLE_LEN],
    ) -> usize {
        let mut count = 0;
        let mut node = self;
        for (i, &b) in input.iter().enumerate().skip(pos) {
            if !b.is_ascii_lowercase() {
                break;
            }
            match &node.children[(b - b'a') as usize] {
                Some(child) => {
                    node = child;
                    if node.is_word && count < out.len() {
                        out[count] = i + 1;
                        count += 1;
                    }
                }
                None => break,
            }
        }
        count
    }

    /// 沿音节表走到 `s`。
    ///
    /// `Some(true)`：终点本身是合法音节（`n`、`shan`）。
    /// `Some(false)`：路径还在，但终点不是音节（`c`、`ch`、`zh`）。
    /// `None`：中途无路（`uo`、`shagn`），或含非小写字母。
    pub fn walk(&self, s: &str) -> Option<bool> {
        let mut node = self;
        for &b in s.as_bytes() {
            if !b.is_ascii_lowercase() {
                return None;
            }
            let idx = (b - b'a') as usize;
            node = node.children.get(idx)?.as_ref()?;
        }
        Some(node.is_word)
    }

    /// Find legal syllables within a bounded Levenshtein distance of `input`.
    ///
    /// Trie branches whose current edit row cannot reach the budget are pruned.
    /// Results are in bytewise lexical order; callers that expose candidate ordering
    /// should apply their own stable domain order.
    pub fn words_within_edit_distance(&self, input: &str, max_distance: u8) -> Vec<(String, u8)> {
        if input.is_empty()
            || input.len() > MAX_SYLLABLE_LEN
            || !input.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Vec::new();
        }

        fn visit(
            node: &SyllableTrie,
            input: &[u8],
            previous: &[u8; MAX_SYLLABLE_LEN + 1],
            prefix: &mut Vec<u8>,
            max_distance: u8,
            out: &mut Vec<(String, u8)>,
        ) {
            for (index, child) in node.children.iter().enumerate() {
                let Some(child) = child else {
                    continue;
                };
                let byte = b'a' + index as u8;
                let mut current = [0; MAX_SYLLABLE_LEN + 1];
                current[0] = previous[0].saturating_add(1);
                let mut row_min = current[0];
                for column in 1..=input.len() {
                    let substitution =
                        previous[column - 1].saturating_add(u8::from(input[column - 1] != byte));
                    let insertion = current[column - 1].saturating_add(1);
                    let deletion = previous[column].saturating_add(1);
                    current[column] = substitution.min(insertion).min(deletion);
                    row_min = row_min.min(current[column]);
                }

                if row_min > max_distance {
                    continue;
                }
                prefix.push(byte);
                if child.is_word && current[input.len()] <= max_distance {
                    out.push((
                        String::from_utf8(prefix.clone()).expect("trie contains ASCII letters"),
                        current[input.len()],
                    ));
                }
                visit(child, input, &current, prefix, max_distance, out);
                prefix.pop();
            }
        }

        let max_distance = max_distance.min(MAX_SYLLABLE_LEN as u8);
        let mut initial = [0; MAX_SYLLABLE_LEN + 1];
        for (index, slot) in initial.iter_mut().enumerate().take(input.len() + 1) {
            *slot = index as u8;
        }
        let mut out = Vec::new();
        visit(
            self,
            input.as_bytes(),
            &initial,
            &mut Vec::with_capacity(MAX_SYLLABLE_LEN),
            max_distance,
            &mut out,
        );
        out
    }
}

/// 最长合法音节字节数（`zhuang` / `chuang` / `shuang`）。
pub const MAX_SYLLABLE_LEN: usize = 6;

/// 构建全音节 Trie
pub fn build_syllable_trie() -> SyllableTrie {
    let mut trie = SyllableTrie::new();
    for &s in SYLLABLES {
        trie.insert(s);
    }
    trie
}

/// Strip apostrophes and return letter-only form plus hard cut offsets
/// (byte indices into the letter-only string). Cuts mark forced syllable
/// boundaries (`pi'ao` → letters `piao`, cut at 2).
pub fn strip_apostrophe_cuts(input: &str) -> (String, Vec<usize>) {
    let mut letters = String::with_capacity(input.len());
    let mut cuts = Vec::new();
    for ch in input.chars() {
        if ch == '\'' {
            let at = letters.len();
            if at > 0 {
                cuts.push(at);
            }
        } else {
            letters.push(ch);
        }
    }
    let n = letters.len();
    cuts.retain(|&c| c > 0 && c < n);
    cuts.sort_unstable();
    cuts.dedup();
    (letters, cuts)
}

/// True when byte span `[start, end)` crosses a hard apostrophe cut.
pub fn span_crosses_hard_cut(start: usize, end: usize, hard_cuts: &[usize]) -> bool {
    hard_cuts.iter().any(|&c| start < c && end > c)
}

/// Maps a byte offset within the apostrophe-stripped letters back to a byte offset
/// within the original `pinyin` string.
///
/// If `letter_offset` covers all non-apostrophe letters in `pinyin`, the returned
/// offset is `pinyin.len()`.
/// If `letter_offset` ends at a syllable boundary followed by apostrophe(s),
/// the trailing apostrophe(s) are consumed as well so that any remainder begins cleanly.
pub fn map_letter_offset_to_pinyin(pinyin: &str, letter_offset: usize) -> usize {
    if letter_offset == 0 {
        return 0;
    }
    let mut letters_seen = 0;
    let mut pinyin_idx = 0;
    for (i, c) in pinyin.char_indices() {
        if c != '\'' {
            letters_seen += 1;
            if letters_seen == letter_offset {
                pinyin_idx = i + c.len_utf8();
                break;
            }
        }
    }
    if letters_seen < letter_offset {
        return pinyin.len();
    }
    let total_letters = pinyin.chars().filter(|&c| c != '\'').count();
    if letter_offset >= total_letters {
        return pinyin.len();
    }
    while pinyin_idx < pinyin.len() && pinyin.as_bytes()[pinyin_idx] == b'\'' {
        pinyin_idx += 1;
    }
    pinyin_idx
}

/// 将全拼输入串拆分为合法音节列表（从左到右贪心最长匹配）
///
/// 例如 "xian" → ["xian"]（而非 ["xi","an"]），
/// "nihao" → ["ni","hao"]。
/// 隔音 `' ` 是硬边界：`"pi'ao"` → `["pi","ao"]`（不会合成 `piao`）。
/// 若存在无法解析的片段（如 "xzxzxz"），返回空 Vec。
pub fn split_syllables(trie: &SyllableTrie, input: &str) -> Vec<String> {
    if input.contains('\'') {
        let mut result = Vec::new();
        for part in input.split('\'') {
            if part.is_empty() {
                continue;
            }
            let sub = split_syllables_dfs(trie, part);
            if sub.is_empty() {
                return Vec::new();
            }
            result.extend(sub);
        }
        return result;
    }
    split_syllables_dfs(trie, input)
}

/// 把小写拼音切成恰好 `count` 个音节。
///
/// 先避开 `n`/`ng` 这类边缘叹词，避免 `xian` 被切成 `xia|n`；没有这种切分时再允许它们，
/// 这样 `danyutan` 的 4 音节是 `dan|yu|ta|n`。同一档里取更长的左音节。
pub fn split_exact_count(input: &str, count: usize) -> Option<Vec<(usize, usize)>> {
    if count == 0 || input.is_empty() || input.len() > 96 || input.len() < count {
        return None;
    }
    if !input.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let trie = shared_syllable_trie();
    let bytes = input.as_bytes();
    find_exact_count(trie, bytes, count, &[], false)
        .or_else(|| find_exact_count(trie, bytes, count, &[], true))
}

/// 按全长汉字词面切分全拼 `raw`，返回音节结束字节序列（相对 `raw`）。
///
/// 用于无码元表 `units` 的补充候选（用户词典、输入历史、残句续接等）：
/// 仅当词面至少 2 个汉字且全部为汉字（一字一音节）时生效；若含字母、数字、标点或切分失败则返回空。
/// 保留用户键入的隔音符硬切边界。
pub fn han_aligned_syllable_ends(raw: &str, text: &str) -> Vec<usize> {
    if raw.is_empty()
        || raw.len() > 96
        || !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'')
    {
        return Vec::new();
    }
    let mut count = 0usize;
    for ch in text.chars() {
        if !is_han_syllable_char(ch) {
            return Vec::new();
        }
        count += 1;
    }
    if count < 2 {
        return Vec::new();
    }
    if !raw.contains('\'') {
        return split_exact_count(raw, count)
            .map(|pieces| pieces.into_iter().map(|(_, end)| end).collect())
            .unwrap_or_default();
    }
    let (letters, cuts) = strip_apostrophe_cuts(raw);
    if letters.len() < count || !letters.bytes().all(|b| b.is_ascii_lowercase()) {
        return Vec::new();
    }
    let trie = shared_syllable_trie();
    let bytes = letters.as_bytes();
    let Some(pieces) = find_exact_count(trie, bytes, count, &cuts, false)
        .or_else(|| find_exact_count(trie, bytes, count, &cuts, true))
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(pieces.len());
    for (_, rel_end) in pieces {
        let mapped = map_letter_offset_to_pinyin(raw, rel_end);
        if out.last().copied() != Some(mapped) {
            out.push(mapped);
        }
    }
    out
}

fn is_han_syllable_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF
    )
}

fn is_marginal_display_syllable(syl: &str) -> bool {
    matches!(syl, "ng" | "hm" | "hng" | "m" | "n")
}

fn find_exact_count(
    trie: &SyllableTrie,
    bytes: &[u8],
    count: usize,
    hard_cuts: &[usize],
    allow_marginal: bool,
) -> Option<Vec<(usize, usize)>> {
    let mut path = Vec::new();
    let mut nodes = 0u32;
    if walk_exact_count(
        trie,
        bytes,
        0,
        count,
        hard_cuts,
        allow_marginal,
        &mut path,
        &mut nodes,
    ) {
        Some(path)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_exact_count(
    trie: &SyllableTrie,
    bytes: &[u8],
    pos: usize,
    count: usize,
    hard_cuts: &[usize],
    allow_marginal: bool,
    path: &mut Vec<(usize, usize)>,
    nodes: &mut u32,
) -> bool {
    if *nodes > 4096 {
        return false;
    }
    *nodes += 1;
    if count == 0 {
        return pos == bytes.len();
    }
    if pos >= bytes.len() {
        return false;
    }
    let mut ends = trie.find_syllables(bytes, pos);
    ends.sort_unstable_by(|a, b| b.cmp(a));
    ends.dedup();
    for end in ends {
        if end <= pos || end > bytes.len() {
            continue;
        }
        if !hard_cuts.is_empty() && span_crosses_hard_cut(pos, end, hard_cuts) {
            continue;
        }
        let Ok(syl) = std::str::from_utf8(&bytes[pos..end]) else {
            continue;
        };
        if !allow_marginal && is_marginal_display_syllable(syl) {
            continue;
        }
        let rest_count = count - 1;
        if bytes.len() - end < rest_count {
            continue;
        }
        path.push((pos, end));
        if walk_exact_count(
            trie,
            bytes,
            end,
            rest_count,
            hard_cuts,
            allow_marginal,
            path,
            nodes,
        ) {
            return true;
        }
        path.pop();
    }
    false
}

pub(crate) fn shared_syllable_trie() -> &'static SyllableTrie {
    static TRIE: std::sync::OnceLock<SyllableTrie> = std::sync::OnceLock::new();
    TRIE.get_or_init(build_syllable_trie)
}

/// 预编辑展示：能切开的音节之间加一个隔音符号 `'`（行业惯例，如 `ni'hao`）。
///
/// 返回 `(展示串, caret_at)`。`caret_at[i]` 是 raw 第 i 个字符前的展示字节偏移，
/// 长度为字符数 + 1。光标正好在音节交界时落在分隔符之后，不停在分隔符上。
/// 整串切不开时，已切开的前缀仍加 `'`，剩下的尾巴原样接在后面。
///
/// 含 ASCII 大写时按字面 token 展示，不插 `'`：`fenxiAI` 不显示成 `fen'xi'AI`，
/// `macOS` 不显示成 `ma'cOS`。大写保留的是用户输入，不是拼音音节边界。
pub fn layout_pinyin(input: &str) -> (String, Vec<usize>) {
    layout_pinyin_aligned(input, None)
}

/// 同 [`layout_pinyin`]。`reading` 是首条候选的读音时，歧义切分跟它的隔音模式对齐
/// （`hunan` + `húnán` → `hu'nan`，而不是贪心最长的 `hun'an`）。对不上就退回贪心。
pub fn layout_pinyin_aligned(input: &str, reading: Option<&str>) -> (String, Vec<usize>) {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut caret_at = vec![0usize; n + 1];
    if n == 0 {
        return (String::new(), caret_at);
    }
    if chars
        .iter()
        .any(|c| !c.is_ascii() || c.is_ascii_uppercase())
    {
        return identity_layout(&chars, caret_at);
    }
    let pieces = reading
        .and_then(|reading| aligned_pieces(input, reading))
        .unwrap_or_else(|| pinyin_pieces(input));
    if pieces.len() < 2 {
        return identity_layout(&chars, caret_at);
    }
    let mut text = String::new();
    let mut disp = 0usize;
    let mut cursor = 0usize;
    for (pi, &(start, end)) in pieces.iter().enumerate() {
        if pi > 0 {
            text.push('\'');
            disp += 1;
            if cursor <= n {
                caret_at[cursor] = disp;
            }
        }
        while cursor < start && cursor < n {
            cursor += 1;
            caret_at[cursor] = disp;
        }
        for ch in chars.iter().take(end).skip(start) {
            text.push(*ch);
            disp += ch.len_utf8();
            cursor += 1;
            if cursor <= n {
                caret_at[cursor] = disp;
            }
        }
    }
    while cursor < n {
        cursor += 1;
        caret_at[cursor] = disp;
    }
    (text, caret_at)
}

fn identity_layout(chars: &[char], mut caret_at: Vec<usize>) -> (String, Vec<usize>) {
    let mut disp = 0usize;
    for (i, ch) in chars.iter().enumerate() {
        disp += ch.len_utf8();
        caret_at[i + 1] = disp;
    }
    (chars.iter().collect(), caret_at)
}

/// 与首条候选读音隔音模式一致的完整切分。用户已键入 `'`、字母对不上、或搜索超预算时返回 `None`。
pub(crate) fn aligned_pieces(input: &str, reading: &str) -> Option<Vec<(usize, usize)>> {
    if input.is_empty() || input.len() > 96 || input.contains('\'') {
        return None;
    }
    if !input.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let body = extract_reading_body(reading)?;
    let trie = shared_syllable_trie();
    let chars: Vec<char> = input.chars().collect();
    if body.contains(' ') {
        let mut syls = Vec::new();
        for tok in body.split_ascii_whitespace() {
            let letters = toneless_letters(tok);
            if letters.is_empty() {
                continue;
            }
            if !trie
                .find_syllables(letters.as_bytes(), 0)
                .contains(&letters.len())
            {
                return None;
            }
            syls.push(letters);
        }
        if syls.is_empty() || syls.concat() != input {
            return None;
        }
        return Some(pieces_from_syllables(&chars, &syls));
    }
    if toneless_letters(body) != input {
        return None;
    }
    let mask = reading_apostrophe_mask(body, input.len())?;
    let bytes = input.as_bytes();
    let mut path: Vec<String> = Vec::new();
    let mut found: Vec<Vec<String>> = Vec::new();
    let mut nodes = 0u32;
    let mut aborted = false;
    search_aligned(
        trie,
        bytes,
        0,
        &mask,
        &mut path,
        &mut found,
        &mut nodes,
        &mut aborted,
    );
    if aborted {
        return None;
    }
    // 隔音模式相同的切分里，少切一刀优先，再偏好更短的首音节（hu|nan 优于 hun|an 以外的同模式碎片）。
    found.sort_by_key(|segs| (segs.len(), segs.first().map(|s| s.len()).unwrap_or(0)));
    let segs = found.into_iter().next()?;
    Some(pieces_from_syllables(&chars, &segs))
}

/// 提取读音主体：紧凑/空格纯拼音原样返回；`词(suí shí)` 取括号内完整读音；
/// 单字内嵌标注 `随(suí)时`（末尾或前导仍有未注音汉字）不覆盖全词，返回 `None`。
fn extract_reading_body(reading: &str) -> Option<&str> {
    let trimmed = reading.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(open) = without_close.rfind('(') {
            let prefix = &without_close[..open];
            let inside = without_close[open + 1..].trim();
            // `随(suí)`（1 字词）或 `随时(suí shí)`（整词括号）；排除 `时随(suí)` 之类单错尾注。
            let prefix_chars = prefix.chars().count();
            let syl_tokens = inside.split_ascii_whitespace().count();
            if !inside.is_empty() && (prefix_chars == 0 || prefix_chars == syl_tokens) {
                return Some(inside);
            }
            return None;
        }
    }
    if trimmed.contains('(') || trimmed.contains(')') {
        return None;
    }
    Some(trimmed)
}

/// `n` / `ng` 这类单辅音是「嗯」，不参与多音节歧义；否则 `nan` 会被切成 `na'n`。
fn counts_for_alignment(syl: &str) -> bool {
    !matches!(syl, "n" | "m" | "ng" | "hm" | "hng")
}

fn search_aligned(
    trie: &SyllableTrie,
    bytes: &[u8],
    pos: usize,
    mask: &[bool],
    path: &mut Vec<String>,
    found: &mut Vec<Vec<String>>,
    nodes: &mut u32,
    aborted: &mut bool,
) {
    if *aborted {
        return;
    }
    if pos == bytes.len() {
        if geyin_letter_mask(path, bytes.len()) == mask {
            found.push(path.clone());
        }
        return;
    }
    *nodes += 1;
    if *nodes > 8192 {
        *aborted = true;
        return;
    }
    let mut ends = trie.find_syllables(bytes, pos);
    ends.reverse();
    for end in ends {
        if end <= pos || end > bytes.len() {
            continue;
        }
        let Ok(syl) = std::str::from_utf8(&bytes[pos..end]) else {
            continue;
        };
        if !counts_for_alignment(syl) {
            continue;
        }
        path.push(syl.to_string());
        search_aligned(trie, bytes, end, mask, path, found, nodes, aborted);
        path.pop();
        if *aborted {
            return;
        }
    }
}

fn geyin_letter_mask(segs: &[String], n: usize) -> Vec<bool> {
    let mut mask = vec![false; n];
    let mut off = 0usize;
    for (i, syl) in segs.iter().enumerate() {
        if i > 0 && matches!(syl.as_bytes().first(), Some(b'a' | b'o' | b'e')) && off < n {
            mask[off] = true;
        }
        off += syl.len();
    }
    mask
}

/// 读音里 `'` 相对无调字母流的位置。`index i` 表示第 i 个字母前有隔音符。
fn reading_apostrophe_mask(reading: &str, letter_len: usize) -> Option<Vec<bool>> {
    let mut mask = vec![false; letter_len];
    let mut letters = 0usize;
    for ch in reading.chars() {
        if ch == '\'' {
            if letters < letter_len {
                mask[letters] = true;
            }
            continue;
        }
        if toneless_base(ch).is_some() {
            letters += 1;
        }
    }
    (letters == letter_len).then_some(mask)
}

fn toneless_letters(reading: &str) -> String {
    reading.chars().filter_map(toneless_base).collect()
}

/// 与 `reading::base_letter` 同一套：去掉声调，`ü` 记成 `v`，隔音符和空格不算字母。
fn toneless_base(c: char) -> Option<char> {
    if ('\u{0300}'..='\u{036F}').contains(&c) || c == '\'' {
        return None;
    }
    Some(match c {
        'ā' | 'á' | 'ǎ' | 'à' => 'a',
        'ō' | 'ó' | 'ǒ' | 'ò' => 'o',
        'ē' | 'é' | 'ě' | 'è' => 'e',
        'ī' | 'í' | 'ǐ' | 'ì' => 'i',
        'ū' | 'ú' | 'ǔ' | 'ù' => 'u',
        'ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' => 'v',
        'ń' | 'ň' | 'ǹ' => 'n',
        'ḿ' => 'm',
        other if other.is_ascii_alphabetic() => other.to_ascii_lowercase(),
        _ => return None,
    })
}

/// 音节片段的字符区间 `[start, end)`。整段能切开时用回溯切分；否则从左贪心，切不动的尾巴自成一段。
fn pinyin_pieces(input: &str) -> Vec<(usize, usize)> {
    let trie = shared_syllable_trie();
    let chars: Vec<char> = input.chars().collect();
    let letters = chars.iter().filter(|c| **c != '\'').count();
    let syls = split_syllables(trie, input);
    let covered: usize = syls.iter().map(|s| s.chars().count()).sum();
    if !syls.is_empty() && covered == letters {
        return pieces_from_syllables(&chars, &syls);
    }
    let bytes = input.as_bytes();
    let mut pieces = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            continue;
        }
        let ends = trie.find_syllables(bytes, i);
        if let Some(&end) = ends.last() {
            pieces.push((i, end));
            i = end;
        } else {
            pieces.push((i, bytes.len()));
            break;
        }
    }
    if pieces.is_empty() {
        pieces.push((0, chars.len()));
    }
    pieces
}

fn pieces_from_syllables(chars: &[char], syls: &[String]) -> Vec<(usize, usize)> {
    let mut pieces = Vec::new();
    let mut i = 0usize;
    for syl in syls {
        while i < chars.len() && chars[i] == '\'' {
            i += 1;
        }
        let start = i;
        for _ in syl.chars() {
            if i < chars.len() {
                i += 1;
            }
        }
        if i > start {
            pieces.push((start, i));
        }
    }
    pieces
}

fn split_syllables_dfs(trie: &SyllableTrie, input: &str) -> Vec<String> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    if n == 0 {
        return Vec::new();
    }
    let mut dead_ends = vec![false; n + 1];
    let mut path = Vec::new();
    if dfs(trie, bytes, 0, n, &mut dead_ends, &mut path) {
        path
    } else {
        Vec::new()
    }
}

fn dfs(
    trie: &SyllableTrie,
    bytes: &[u8],
    pos: usize,
    n: usize,
    dead_ends: &mut [bool],
    path: &mut Vec<String>,
) -> bool {
    if pos == n {
        return true;
    }
    if dead_ends[pos] {
        return false;
    }
    let ends = trie.find_syllables(bytes, pos);
    // ends 从短到长排序，rev() 优先贪心尝试最长合法音节，遇死胡同自动回溯
    for &end in ends.iter().rev() {
        if end <= pos || end > n {
            continue;
        }
        let syl = match std::str::from_utf8(&bytes[pos..end]) {
            Ok(s) => s,
            Err(_) => continue,
        };
        path.push(syl.to_string());
        if dfs(trie, bytes, end, n, dead_ends, path) {
            return true;
        }
        path.pop();
    }
    dead_ends[pos] = true;
    false
}

/// `split_syllables(trie, input)` 各音节首字母连成的串是否恰为 `key`。
///
/// 与 `split_syllables` 同一切分（贪心最长 + 死胡同回溯），但不分配——
/// 简拼整词种子要对声母前缀范围内的每一行做此判定。
pub fn split_initials_eq(trie: &SyllableTrie, input: &str, key: &str) -> bool {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || bytes.contains(&b'\'') {
        let syls = split_syllables(trie, input);
        return !syls.is_empty()
            && syls.len() == key.len()
            && syls
                .iter()
                .zip(key.bytes())
                .all(|(s, k)| s.as_bytes()[0] == k);
    }
    let mut starts = [0u8; 64];
    let mut depth = 0usize;
    let mut dead = 0u64;
    if !dfs_starts(trie, bytes, 0, &mut dead, &mut starts, &mut depth) {
        return false;
    }
    depth == key.len()
        && starts[..depth]
            .iter()
            .zip(key.bytes())
            .all(|(&s, k)| bytes[s as usize] == k)
}

fn dfs_starts(
    trie: &SyllableTrie,
    bytes: &[u8],
    pos: usize,
    dead: &mut u64,
    starts: &mut [u8; 64],
    depth: &mut usize,
) -> bool {
    let n = bytes.len();
    if pos == n {
        return true;
    }
    if (*dead >> pos) & 1 == 1 {
        return false;
    }
    let mut ends = [0usize; MAX_SYLLABLE_LEN];
    let k = trie.syllable_ends(bytes, pos, &mut ends);
    for &end in ends[..k].iter().rev() {
        if end <= pos || end > n {
            continue;
        }
        starts[*depth] = pos as u8;
        *depth += 1;
        if dfs_starts(trie, bytes, end, dead, starts, depth) {
            return true;
        }
        *depth -= 1;
    }
    *dead |= 1 << pos;
    false
}

/// First legal non-maximal left cut of an atomic syllable that leaves a legal
/// remainder. Prefers the **longest** proper prefix with length ≥ 2
/// (`piao` → `pi`+`ao`; refuses `ao` → `a`+`o` zero-initial snowstorm).
pub fn first_alternate_syllable_split(trie: &SyllableTrie, syl: &str) -> Option<usize> {
    if syl.contains('\'') || syl.is_empty() {
        return None;
    }
    let bytes = syl.as_bytes();
    let mut ends = trie.find_syllables(bytes, 0);
    if !ends.iter().any(|&e| e == bytes.len()) {
        return None; // not itself a closed syllable
    }
    ends.sort_unstable();
    for &end in ends.iter().rev() {
        if end >= bytes.len() || end < 2 {
            continue;
        }
        let right = &syl[end..];
        if !split_syllables_dfs(trie, right).is_empty() {
            return Some(end);
        }
    }
    None
}

/// Rewrite preedit by inserting `'` at the first alternate split of the
/// syllable under `caret` (char index). No-op → `None`.
pub fn apply_split_syllable(trie: &SyllableTrie, preedit: &str, caret: usize) -> Option<String> {
    if preedit.is_empty() {
        return None;
    }
    let chars: Vec<char> = preedit.chars().collect();
    let caret = caret.min(chars.len());
    // Locate the contiguous [a-z] run containing caret (or ending at caret).
    let focus = if caret == 0 {
        0
    } else {
        caret.saturating_sub(1)
    };
    if !chars.get(focus).is_some_and(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let mut start = focus;
    while start > 0 && chars[start - 1].is_ascii_lowercase() {
        start -= 1;
    }
    let mut end = focus + 1;
    while end < chars.len() && chars[end].is_ascii_lowercase() {
        end += 1;
    }
    let syl: String = chars[start..end].iter().collect();
    let cut = first_alternate_syllable_split(trie, &syl)?;
    let mut out = String::with_capacity(preedit.len() + 1);
    for (i, ch) in chars.iter().enumerate() {
        if i == start + cut {
            out.push('\'');
        }
        out.push(*ch);
    }
    if out == preedit {
        return None;
    }
    Some(out)
}

/// True when `syl` is not a proper prefix of any longer legal syllable
/// (`ha` → false because of `hao`; `hao` → true; `ku` → false because of `kua`).
pub fn syllable_is_maximal(syl: &str) -> bool {
    if syl.is_empty() {
        return false;
    }
    !SYLLABLES
        .iter()
        .any(|t| *t != syl && t.starts_with(syl) && t.len() > syl.len())
}

/// Whether a candidate is a **dictionary whole word** covering every syllable.
///
/// Lattice always emits a full-span path (e.g. 你+好+酷 → 「你好酷」 with
/// `consumed == 3` and `word_count > 1`). That is not a 整词. Only
/// `word_count == 1` (or unknown 0 with a covering surface) counts as a match.
pub fn candidate_is_whole_word(
    text: &str,
    syllable_count: usize,
    consumed_syllable_count: usize,
    word_count: usize,
) -> bool {
    if word_count > 1 {
        return false;
    }
    if syllable_count == 0 || text.is_empty() {
        return false;
    }
    if consumed_syllable_count > 0 {
        return consumed_syllable_count >= syllable_count;
    }
    if text.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    text.chars().count() >= syllable_count
}

/// Enter PerCharSelecting when the preedit is a complete multi-syllable split
/// and no candidate is a single dictionary word covering every syllable.
pub fn should_enter_per_char_selecting(
    preedit: &str,
    syllables: &[String],
    candidates: impl IntoIterator<Item = (String, usize, usize)>,
) -> bool {
    if preedit.is_empty() || preedit.chars().any(|c| c.is_ascii_uppercase()) {
        return false;
    }
    if syllables.len() < 2 {
        return false;
    }
    !candidates.into_iter().any(|(text, consumed, word_count)| {
        candidate_is_whole_word(&text, syllables.len(), consumed, word_count)
    })
}

/// Auto-enter while typing: same whole-word rule as Space, plus the preedit
/// must have changed, the previous phase must not already be per-char, **and
/// the last syllable must be maximal**. Otherwise `niha` (`ni`+`ha`) would
/// steal the `o` of `hao` and the lookup window disappears.
/// Typing never crosses into PerCharSelecting (InsertText would leak to the host).
pub fn should_auto_enter_per_char(
    _old_was_per_char: bool,
    _old_preedit: &str,
    _new_preedit: &str,
    _syllables: &[String],
    _candidates: impl IntoIterator<Item = (String, usize, usize)>,
) -> bool {
    false
}

#[cfg(test)]
mod per_char_policy_tests {
    use super::*;

    fn syls(input: &str) -> Vec<String> {
        split_syllables(&build_syllable_trie(), input)
    }

    #[test]
    fn walk_distinguishes_open_prefix_closed_syllable_and_dead_string() {
        let trie = build_syllable_trie();
        assert_eq!(trie.walk("c"), Some(false));
        assert_eq!(trie.walk("ch"), Some(false));
        assert_eq!(trie.walk("zh"), Some(false));
        assert_eq!(trie.walk("n"), Some(true));
        assert_eq!(trie.walk("shan"), Some(true));
        assert_eq!(trie.walk("uo"), None);
        assert_eq!(trie.walk("shagn"), None);
    }

    #[test]
    fn trie_edit_search_finds_bounded_legal_syllables() {
        let trie = build_syllable_trie();
        let matches = trie.words_within_edit_distance("shangh", 1);
        assert!(matches
            .iter()
            .any(|(word, distance)| word == "shang" && *distance == 1));
        assert!(!matches.iter().any(|(word, _)| word == "shan"));
        assert!(trie
            .words_within_edit_distance("uo", 2)
            .iter()
            .any(|(word, distance)| word == "ou" && *distance == 2));
        assert!(trie.words_within_edit_distance("?", 2).is_empty());
        assert!(trie.words_within_edit_distance("shangha", 1).is_empty());
    }

    #[test]
    fn nihaoku_splits_left_to_right() {
        assert_eq!(syls("nihaoku"), ["ni", "hao", "ku"]);
        assert_eq!(syls("nihao"), ["ni", "hao"]);
        assert!(syls("nih").is_empty());
        assert!(syls("wm").is_empty());
        assert_eq!(syls("niha"), ["ni", "ha"]);
    }

    #[test]
    fn exact_count_keeps_marginal_syllables_for_a_han_aligned_word() {
        assert_eq!(
            split_exact_count("danyutan", 4),
            Some(vec![(0, 3), (3, 5), (5, 7), (7, 8)])
        );
        assert_eq!(
            split_exact_count("danyutan", 3),
            Some(vec![(0, 3), (3, 5), (5, 8)])
        );
        assert_eq!(split_exact_count("xian", 2), Some(vec![(0, 2), (2, 4)]));
        assert_eq!(split_exact_count("hunan", 2), Some(vec![(0, 3), (3, 5)]));
    }

    #[test]
    fn apostrophe_is_hard_syllable_boundary() {
        assert_eq!(syls("pi'ao"), ["pi", "ao"]);
        assert_eq!(syls("xi'an"), ["xi", "an"]);
        assert_eq!(syls("piao"), ["piao"]);
        let (letters, cuts) = strip_apostrophe_cuts("pi'ao");
        assert_eq!(letters, "piao");
        assert_eq!(cuts, vec![2]);
    }

    #[test]
    fn split_syllable_rewrites_piao_to_pi_ao() {
        let t = build_syllable_trie();
        assert_eq!(first_alternate_syllable_split(&t, "piao"), Some(2));
        assert_eq!(
            apply_split_syllable(&t, "piao", 4).as_deref(),
            Some("pi'ao")
        );
        assert_eq!(apply_split_syllable(&t, "pi'ao", 5), None);
    }

    #[test]
    fn last_syllable_maximal_blocks_prefix_syllables() {
        assert!(!syllable_is_maximal("ha"));
        assert!(syllable_is_maximal("hao"));
        assert!(!syllable_is_maximal("ku"));
        assert!(syllable_is_maximal("kuang"));
        assert!(!syllable_is_maximal("ni"));
    }

    #[test]
    fn concatenation_is_not_a_whole_word() {
        assert!(!candidate_is_whole_word("你好", 3, 2, 1));
        assert!(!candidate_is_whole_word("你好酷", 3, 3, 3));
        assert!(candidate_is_whole_word("你好酷", 3, 3, 1));
        assert!(candidate_is_whole_word("你好酷", 3, 0, 1));
        assert!(candidate_is_whole_word("你好", 2, 2, 1));
        assert!(!candidate_is_whole_word("nihaoku", 3, 0, 0));
    }

    #[test]
    fn enter_when_no_dictionary_whole_word() {
        let s = syls("nihaoku");
        assert!(should_enter_per_char_selecting(
            "nihaoku",
            &s,
            vec![("你好酷".into(), 3, 3)],
        ));
        assert!(!should_enter_per_char_selecting(
            "nihaoku",
            &s,
            vec![("你好酷".into(), 3, 1)],
        ));
        assert!(should_enter_per_char_selecting("nihaoku", &s, vec![]));
        assert!(!should_enter_per_char_selecting("ni", &syls("ni"), vec![]));
        assert!(!should_enter_per_char_selecting(
            "nih",
            &syls("nih"),
            vec![]
        ));
        assert!(!should_enter_per_char_selecting("wm", &syls("wm"), vec![]));
        assert!(!should_enter_per_char_selecting(
            "nihao",
            &syls("nihao"),
            vec![("你好".into(), 2, 1)],
        ));
        // Closed remainder after prefix 你好: kuaileni-class → still enter.
        assert!(should_enter_per_char_selecting(
            "nihaoku",
            &s,
            vec![("你好".into(), 2, 1)],
        ));
    }

    #[test]
    fn typing_never_auto_enters_per_char() {
        let concat2 = vec![("泥哈".into(), 2, 2)];
        assert!(!should_auto_enter_per_char(
            false,
            "niha",
            "nihao",
            &syls("nihao"),
            concat2,
        ));
        assert!(!should_auto_enter_per_char(
            false,
            "nihaok",
            "nihaoku",
            &syls("nihaoku"),
            vec![("你好酷".into(), 3, 3)],
        ));
    }

    #[test]
    fn split_initials_eq_matches_split_syllables() {
        let trie = build_syllable_trie();
        let reference = |py: &str| -> Option<String> {
            let syls = split_syllables(&trie, py);
            (!syls.is_empty()).then(|| syls.iter().map(|s| &s[..1]).collect())
        };
        let mut inputs: Vec<String> = vec![
            "".into(),
            "xian".into(),
            "xi'an".into(),
            "zhongguo".into(),
            "zho".into(),
            "nih".into(),
            "fangan".into(),
            "zhonghuarenmingongheguo".into(),
            "x".repeat(70),
        ];
        let some = [
            "a", "an", "e", "er", "ge", "gu", "guo", "ni", "nin", "xi", "xian", "zh", "zhong",
        ];
        for a in some {
            for b in some {
                for c in some {
                    inputs.push(format!("{a}{b}{c}"));
                }
            }
        }
        for py in &inputs {
            let want = reference(py);
            for key in [
                want.clone().unwrap_or_default(),
                "zg".into(),
                "x".into(),
                "nxa".into(),
            ] {
                assert_eq!(
                    split_initials_eq(&trie, py, &key),
                    want.as_deref() == Some(key.as_str()),
                    "py={py} key={key}"
                );
            }
        }
    }

    #[test]
    fn layout_pinyin_separates_syllables_with_apostrophe_and_skips_it() {
        let (text, caret) = layout_pinyin("nihao");
        assert_eq!(text, "ni'hao");
        assert_eq!(caret[0], 0);
        assert_eq!(caret[2], "ni'".len(), "音节交界的光标在分隔符之后");
        assert_eq!(caret[5], text.len());
        assert_eq!(text.as_bytes()[caret[2] - 1], b'\'');
        assert_eq!(text.as_bytes()[caret[2]], b'h');
    }

    #[test]
    fn layout_pinyin_keeps_a_single_syllable_and_an_unparsed_tail() {
        assert_eq!(layout_pinyin("ni").0, "ni");
        assert_eq!(layout_pinyin("xian").0, "xian");
        assert_eq!(layout_pinyin("nih").0, "ni'h");
        assert_eq!(layout_pinyin("pi'ao").0, "pi'ao");
        let (text, caret) = layout_pinyin("pi'ao");
        assert_eq!(caret[2], "pi'".len());
        assert_eq!(text, "pi'ao");
    }

    #[test]
    fn layout_pinyin_does_not_split_mixed_case_tokens() {
        for input in ["fenxiAI", "macOS", "niHao", "Agu", "CPU"] {
            assert_eq!(layout_pinyin(input).0, input, "{input} must stay literal");
        }
        let (text, caret) = layout_pinyin("fenxiAI");
        assert_eq!(text, "fenxiAI");
        assert_eq!(caret[5], 5, "literal layout keeps one byte per char");
        assert_eq!(caret[7], 7);
    }

    #[test]
    fn layout_pinyin_follows_the_preferred_reading() {
        assert_eq!(layout_pinyin("hunan").0, "hun'an");
        let (text, caret) = layout_pinyin_aligned("hunan", Some("húnán"));
        assert_eq!(text, "hu'nan");
        assert_eq!(caret[2], "hu'".len(), "光标停在与读音一致的音节之后");
        assert_eq!(layout_pinyin_aligned("hunan", Some("hūn'àn")).0, "hun'an");
        assert_eq!(layout_pinyin_aligned("xian", Some("xiān")).0, "xian");
        assert_eq!(layout_pinyin_aligned("xian", Some("xī'ān")).0, "xi'an");
        assert_eq!(layout_pinyin_aligned("nihao", Some("nǐhǎo")).0, "ni'hao");
        // 用户已经键入的隔音符是硬边界，不用读音重切。
        assert_eq!(layout_pinyin_aligned("xi'an", Some("xiān")).0, "xi'an");
        // 字母对不上就保持贪心。
        assert_eq!(layout_pinyin_aligned("hunan", Some("hú'nán")).0, "hun'an");
    }

    #[test]
    fn split_syllables_backtracking() {
        let trie = build_syllable_trie();
        assert_eq!(split_syllables(&trie, "jinguo"), vec!["jin", "guo"]);
        assert_eq!(split_syllables(&trie, "sanguo"), vec!["san", "guo"]);
        assert_eq!(split_syllables(&trie, "hanguo"), vec!["han", "guo"]);
        assert_eq!(split_syllables(&trie, "xian"), vec!["xian"]);
        assert_eq!(split_syllables(&trie, "xi'an"), vec!["xi", "an"]);
    }

    #[test]
    fn map_letter_offset_to_pinyin_cases() {
        assert_eq!(map_letter_offset_to_pinyin("xi'an", 0), 0);
        assert_eq!(map_letter_offset_to_pinyin("xi'an", 2), 3);
        assert_eq!(map_letter_offset_to_pinyin("xi'an", 4), 5);
        assert_eq!(map_letter_offset_to_pinyin("xi'an'men", 2), 3);
        assert_eq!(map_letter_offset_to_pinyin("xi'an'men", 4), 6);
        assert_eq!(map_letter_offset_to_pinyin("xi'an'men", 7), 9);
        assert_eq!(map_letter_offset_to_pinyin("xian", 2), 2);
        assert_eq!(map_letter_offset_to_pinyin("xian", 4), 4);
    }

    #[test]
    fn layout_pinyin_aligned_supports_spaced_and_parenthesized_readings() {
        assert_eq!(layout_pinyin_aligned("hunan", Some("hú nán")).0, "hu'nan");
        assert_eq!(layout_pinyin_aligned("hunan", Some("hūn àn")).0, "hun'an");
        assert_eq!(
            layout_pinyin_aligned("hunan", Some("昏暗(hūn àn)")).0,
            "hun'an"
        );
        assert_eq!(
            layout_pinyin_aligned(
                "shurufahouxuanci",
                Some("输入法后续按次(shū rù fǎ hòu xù àn cì)")
            )
            .0,
            "shu'ru'fa'hou'xu'an'ci"
        );
        // 单字内嵌标注 `随(suí)时` 不代表整词读音，不误当作完整读音对齐。
        assert_eq!(aligned_pieces("suishi", "随(suí)时"), None);
    }

    #[test]
    fn han_aligned_syllable_ends_follows_han_count_and_respects_non_han() {
        assert_eq!(
            han_aligned_syllable_ends("shurufahouxuanci", "输入法后续按次"),
            vec![3, 5, 7, 10, 12, 14, 16]
        );
        assert_eq!(
            han_aligned_syllable_ends("shurufahouxuanci", "输入法候选词"),
            vec![3, 5, 7, 10, 14, 16]
        );
        assert_eq!(han_aligned_syllable_ends("xian", "西安"), vec![2, 4]);
        assert_eq!(han_aligned_syllable_ends("xian", "先"), Vec::<usize>::new());
        assert_eq!(
            han_aligned_syllable_ends("shu'rufahouxuanci", "输入法后续按次"),
            vec![4, 6, 8, 11, 13, 15, 17]
        );
        // 含标点/ASCII 的混合词面不按字符数切分拼音。
        assert!(han_aligned_syllable_ends("nihao", "你好！").is_empty());
        assert!(han_aligned_syllable_ends("fenxiai", "分析AI").is_empty());
    }
}
