use std::collections::HashMap;

/// Trie 词典 —— 同步 Fast Path，阻塞 < 1ms
///
/// # 实现
/// - 标准 Trie 树，按拼音前缀匹配
/// - 每个节点存储关联的候选词列表
/// - 支持前缀搜索，返回最佳匹配候选
pub struct TrieDict {
    root: TrieNode,
    /// 总词条数
    entry_count: usize,
}

#[derive(Default)]
struct TrieNode {
    children: HashMap<char, TrieNode>,
    /// 该节点对应的候选词（按频率排序）
    candidates: Vec<DictEntry>,
}

#[derive(Debug, Clone)]
pub struct DictEntry {
    pub text: String,
    pub pinyin: String,
    /// 词频（越高越靠前）
    pub frequency: u32,
}

impl TrieDict {
    pub fn new() -> Self {
        Self {
            root: TrieNode::default(),
            entry_count: 0,
        }
    }

    /// 从词条列表构建 Trie
    pub fn from_entries(entries: Vec<DictEntry>) -> Self {
        let mut dict = Self::new();
        for entry in entries {
            dict.insert(entry);
        }
        dict
    }

    /// 插入一个词条
    pub fn insert(&mut self, entry: DictEntry) {
        let mut node = &mut self.root;
        for ch in entry.pinyin.chars() {
            node = node.children.entry(ch).or_default();
        }
        node.candidates.push(entry);
        node.candidates
            .sort_by_key(|e| std::cmp::Reverse(e.frequency));
        self.entry_count += 1;
    }

    /// 按拼音前缀搜索候选词
    ///
    /// 返回按频率排序的候选词列表（最多 max_results 个）
    pub fn search(&self, prefix: &str, max_results: usize) -> Vec<DictEntry> {
        // 遍历到前缀对应的节点
        let mut node = &self.root;
        for ch in prefix.chars() {
            match node.children.get(&ch) {
                Some(n) => node = n,
                None => return Vec::new(),
            }
        }

        // 收集该节点及所有子树的候选词
        let mut results = Vec::new();
        self.collect_entries(node, &mut results);
        results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
        results.truncate(max_results);
        results
    }

    /// 递归收集子树的所有词条
    fn collect_entries(&self, node: &TrieNode, results: &mut Vec<DictEntry>) {
        results.extend(node.candidates.clone());
        for child in node.children.values() {
            self.collect_entries(child, results);
        }
    }

    /// 总词条数
    pub fn len(&self) -> usize {
        self.entry_count
    }

    pub fn is_empty(&self) -> bool {
        self.entry_count == 0
    }
}

/// 构建基础内置词典（约 100 条常用词）
pub fn build_basic_dictionary() -> TrieDict {
    let entries = vec![
        // 单字
        DictEntry {
            text: "我".into(),
            pinyin: "wo".into(),
            frequency: 10000,
        },
        DictEntry {
            text: "你".into(),
            pinyin: "ni".into(),
            frequency: 9500,
        },
        DictEntry {
            text: "他".into(),
            pinyin: "ta".into(),
            frequency: 9000,
        },
        DictEntry {
            text: "她".into(),
            pinyin: "ta".into(),
            frequency: 8500,
        },
        DictEntry {
            text: "是".into(),
            pinyin: "shi".into(),
            frequency: 12000,
        },
        DictEntry {
            text: "的".into(),
            pinyin: "de".into(),
            frequency: 15000,
        },
        DictEntry {
            text: "了".into(),
            pinyin: "le".into(),
            frequency: 14000,
        },
        DictEntry {
            text: "在".into(),
            pinyin: "zai".into(),
            frequency: 11000,
        },
        DictEntry {
            text: "不".into(),
            pinyin: "bu".into(),
            frequency: 10000,
        },
        DictEntry {
            text: "有".into(),
            pinyin: "you".into(),
            frequency: 9500,
        },
        DictEntry {
            text: "人".into(),
            pinyin: "ren".into(),
            frequency: 9000,
        },
        DictEntry {
            text: "这".into(),
            pinyin: "zhe".into(),
            frequency: 8500,
        },
        DictEntry {
            text: "中".into(),
            pinyin: "zhong".into(),
            frequency: 8000,
        },
        DictEntry {
            text: "大".into(),
            pinyin: "da".into(),
            frequency: 8500,
        },
        DictEntry {
            text: "为".into(),
            pinyin: "wei".into(),
            frequency: 7500,
        },
        DictEntry {
            text: "上".into(),
            pinyin: "shang".into(),
            frequency: 8000,
        },
        DictEntry {
            text: "个".into(),
            pinyin: "ge".into(),
            frequency: 9000,
        },
        DictEntry {
            text: "国".into(),
            pinyin: "guo".into(),
            frequency: 7000,
        },
        DictEntry {
            text: "们".into(),
            pinyin: "men".into(),
            frequency: 9500,
        },
        DictEntry {
            text: "到".into(),
            pinyin: "dao".into(),
            frequency: 8000,
        },
        // 双字词
        DictEntry {
            text: "我们".into(),
            pinyin: "women".into(),
            frequency: 5000,
        },
        DictEntry {
            text: "他们".into(),
            pinyin: "tamen".into(),
            frequency: 4800,
        },
        DictEntry {
            text: "中国".into(),
            pinyin: "zhongguo".into(),
            frequency: 4500,
        },
        DictEntry {
            text: "可以".into(),
            pinyin: "keyi".into(),
            frequency: 4200,
        },
        DictEntry {
            text: "什么".into(),
            pinyin: "shenme".into(),
            frequency: 4000,
        },
        DictEntry {
            text: "自己".into(),
            pinyin: "ziji".into(),
            frequency: 3800,
        },
        DictEntry {
            text: "知道".into(),
            pinyin: "zhidao".into(),
            frequency: 3600,
        },
        DictEntry {
            text: "没有".into(),
            pinyin: "meiyou".into(),
            frequency: 3500,
        },
        DictEntry {
            text: "一个".into(),
            pinyin: "yige".into(),
            frequency: 3400,
        },
        DictEntry {
            text: "时候".into(),
            pinyin: "shihou".into(),
            frequency: 3300,
        },
        DictEntry {
            text: "工作".into(),
            pinyin: "gongzuo".into(),
            frequency: 3000,
        },
        DictEntry {
            text: "问题".into(),
            pinyin: "wenti".into(),
            frequency: 2900,
        },
        DictEntry {
            text: "时间".into(),
            pinyin: "shijian".into(),
            frequency: 2800,
        },
        DictEntry {
            text: "现在".into(),
            pinyin: "xianzai".into(),
            frequency: 2700,
        },
        DictEntry {
            text: "可能".into(),
            pinyin: "keneng".into(),
            frequency: 2600,
        },
        DictEntry {
            text: "出来".into(),
            pinyin: "chulai".into(),
            frequency: 2500,
        },
        DictEntry {
            text: "生活".into(),
            pinyin: "shenghuo".into(),
            frequency: 2400,
        },
        DictEntry {
            text: "因为".into(),
            pinyin: "yinwei".into(),
            frequency: 2300,
        },
        DictEntry {
            text: "如果".into(),
            pinyin: "ruguo".into(),
            frequency: 2200,
        },
        DictEntry {
            text: "所以".into(),
            pinyin: "suoyi".into(),
            frequency: 2100,
        },
        // 更多常用词
        DictEntry {
            text: "你好".into(),
            pinyin: "nihao".into(),
            frequency: 3500,
        },
        DictEntry {
            text: "谢谢".into(),
            pinyin: "xiexie".into(),
            frequency: 3000,
        },
        DictEntry {
            text: "今天".into(),
            pinyin: "jintian".into(),
            frequency: 3200,
        },
        DictEntry {
            text: "明天".into(),
            pinyin: "mingtian".into(),
            frequency: 3000,
        },
        DictEntry {
            text: "昨天".into(),
            pinyin: "zuotian".into(),
            frequency: 2800,
        },
        DictEntry {
            text: "喜欢".into(),
            pinyin: "xihuan".into(),
            frequency: 2600,
        },
        DictEntry {
            text: "东西".into(),
            pinyin: "dongxi".into(),
            frequency: 2500,
        },
        DictEntry {
            text: "电脑".into(),
            pinyin: "diannao".into(),
            frequency: 2000,
        },
        DictEntry {
            text: "手机".into(),
            pinyin: "shouji".into(),
            frequency: 2200,
        },
        DictEntry {
            text: "朋友".into(),
            pinyin: "pengyou".into(),
            frequency: 2400,
        },
    ];

    TrieDict::from_entries(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exact_match() {
        let dict = build_basic_dictionary();
        let results = dict.search("wo", 5);
        assert!(results.iter().any(|e| e.text == "我"));
    }

    #[test]
    fn test_prefix_match() {
        let dict = build_basic_dictionary();
        let results = dict.search("zhong", 5);
        assert!(results.iter().any(|e| e.text == "中"));
        assert!(results.iter().any(|e| e.text == "中国"));
    }

    #[test]
    fn test_no_match() {
        let dict = build_basic_dictionary();
        let results = dict.search("xyz", 5);
        assert!(results.is_empty());
    }

    #[test]
    fn test_empty_search() {
        let dict = build_basic_dictionary();
        let results = dict.search("", 5);
        // 空前缀返回根节点下所有词条
        assert!(!results.is_empty());
    }

    #[test]
    fn test_max_results() {
        let dict = build_basic_dictionary();
        let results = dict.search("t", 3);
        assert!(results.len() <= 3);
    }
}
