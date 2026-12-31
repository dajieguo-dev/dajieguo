//! 浏览器与桌面操作的紧凑观测（Compact Observations）：
//! - 按会话记录上一次快照文本与截图摘要；
//! - 若新快照与上一次完全相同，直接折成单行无变化提示；
//! - 若头部（URL/标题或应用名）未变且行级变化比例 < 35%，输出语义增量 diff（`+`/`-`）替代全量重复树；
//! - 若连续两次截图字节摘要一致，省略重复图片附件以节省视觉 Token。

use std::collections::{HashMap, HashSet};

use djg_core::tool::content_digest;
use parking_lot::Mutex;

const MAX_SESSIONS: usize = 64;
const MIN_LINES_FOR_DIFF: usize = 12;

#[derive(Clone, Default)]
struct LastObservation {
    text: Option<String>,
    image_digest: Option<String>,
}

/// 线程安全的每会话观测缓存（分别挂在 `BrowserTool` 和 `ComputerTool` 实例上）。
#[derive(Default)]
pub(crate) struct ObservationCache {
    sessions: Mutex<HashMap<String, LastObservation>>,
}

impl ObservationCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn entry<'a>(map: &'a mut HashMap<String, LastObservation>, session_id: &str) -> &'a mut LastObservation {
        if map.len() >= MAX_SESSIONS
            && !map.contains_key(session_id)
            && let Some(key) = map.keys().next().cloned()
        {
            map.remove(&key);
        }
        map.entry(session_id.to_string()).or_default()
    }

    /// 将完整观测文本压缩为紧凑增量（若适合）；当 `full` 为真、页面切换或变化较大时原样返回。
    /// 无论返回全文还是 diff，内部基线都会更新为本次最新完整文本。
    pub(crate) fn compact_text(&self, session_id: &str, current: &str, full: bool) -> String {
        let mut map = self.sessions.lock();
        let entry = Self::entry(&mut map, session_id);
        let prev = entry.text.replace(current.to_string());
        if full {
            return current.to_string();
        }
        let Some(prev) = prev else {
            return current.to_string();
        };
        diff_snapshot(&prev, current)
    }

    /// 判断一张截图是否与该会话上一次截图完全相同；若不同则更新缓存并返回 `false`。
    pub(crate) fn is_duplicate_image(&self, session_id: &str, bytes: &[u8]) -> bool {
        let digest = content_digest(bytes);
        let mut map = self.sessions.lock();
        let entry = Self::entry(&mut map, session_id);
        if entry.image_digest.as_deref() == Some(digest.as_str()) {
            return true;
        }
        entry.image_digest = Some(digest);
        false
    }
}

/// 计算两份结构化快照之间的紧凑语义 diff。
/// 同时支持两类快照：
/// 1. 浏览器 `window.__djg_snapshot()` 返回的单行 JSON（`{ url, title, elements: [...], text }`）；
/// 2. 桌面端 `computer` 返回的多行无障碍元素树。
pub(crate) fn diff_snapshot(prev: &str, current: &str) -> String {
    if prev == current {
        let lines = current.lines().count();
        return format!(
            "[No UI change since previous snapshot ({lines} lines unchanged). Pass `full: true` if you need the full snapshot again.]"
        );
    }

    if let Some(json_diff) = diff_browser_json_snapshot(prev, current) {
        return json_diff;
    }

    let prev_lines: Vec<&str> = prev.lines().collect();
    let cur_lines: Vec<&str> = current.lines().collect();
    if prev_lines.len() < MIN_LINES_FOR_DIFF || cur_lines.len() < MIN_LINES_FOR_DIFF {
        return current.to_string();
    }

    // 第一行通常是 URL/标题或前台应用头信息；头变了说明已切页/切应用，直接发全量更安全。
    if prev_lines.first() != cur_lines.first() {
        return current.to_string();
    }

    let prev_set: HashSet<&str> = prev_lines.iter().skip(1).copied().collect();
    let cur_set: HashSet<&str> = cur_lines.iter().skip(1).copied().collect();

    let added: Vec<&str> = cur_lines.iter().skip(1).copied().filter(|l| !prev_set.contains(l)).collect();
    let removed: Vec<&str> = prev_lines.iter().skip(1).copied().filter(|l| !cur_set.contains(l)).collect();

    let changed = added.len() + removed.len();
    let total = cur_lines.len().max(1);
    // 集合丢失顺序及重复次数，不能把行重排或同名项增减描述成没有变化。
    if changed == 0 || removed.len() > 40 || added.len() > 80 {
        return current.to_string();
    }
    // 变化比例 >= 35% 时全量可读性更高，不强行拼 diff
    if changed * 100 >= total * 35 {
        return current.to_string();
    }

    let unchanged = cur_lines.len().saturating_sub(1 + added.len());
    let mut out = String::new();
    if let Some(header) = cur_lines.first() {
        out.push_str(header);
        out.push('\n');
    }
    out.push_str(&format!(
        "[Compact observation diff: {unchanged} unchanged lines omitted; +{add} / -{rem}. Pass `full: true` for full snapshot.]\n",
        add = added.len(),
        rem = removed.len(),
    ));
    for line in removed.iter().take(40) {
        out.push_str("- ");
        out.push_str(line);
        out.push('\n');
    }
    for line in added.iter().take(80) {
        out.push_str("+ ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 专门处理内置浏览器 `window.__djg_snapshot()` 返回的单行 JSON：
/// 若两份快照 URL 一致且元素变化 < 35%，返回紧凑的元素级语义 diff 与文本变化。
fn diff_browser_json_snapshot(prev: &str, current: &str) -> Option<String> {
    let p_val: serde_json::Value = serde_json::from_str(prev.trim()).ok()?;
    let c_val: serde_json::Value = serde_json::from_str(current.trim()).ok()?;
    let p_url = p_val.get("url")?.as_str()?;
    let c_url = c_val.get("url")?.as_str()?;
    if p_url != c_url
        || ["tab_id", "offset", "next_offset", "scroll", "element_count"].iter().any(|k| p_val.get(*k) != c_val.get(*k))
    {
        return None;
    }
    let p_elems: Vec<&str> = p_val.get("elements")?.as_array()?.iter().filter_map(|v| v.as_str()).collect();
    let c_elems: Vec<&str> = c_val.get("elements")?.as_array()?.iter().filter_map(|v| v.as_str()).collect();
    if p_elems.len() < MIN_LINES_FOR_DIFF || c_elems.len() < MIN_LINES_FOR_DIFF {
        return None;
    }
    let p_set: HashSet<&str> = p_elems.iter().copied().collect();
    let c_set: HashSet<&str> = c_elems.iter().copied().collect();
    let added: Vec<&str> = c_elems.iter().copied().filter(|e| !p_set.contains(e)).collect();
    let removed: Vec<&str> = p_elems.iter().copied().filter(|e| !c_set.contains(e)).collect();
    let changed = added.len() + removed.len();
    if (changed == 0 && p_elems != c_elems)
        || changed * 100 >= c_elems.len().max(1) * 35
        || removed.len() > 40
        || added.len() > 80
    {
        return None;
    }

    let c_title = c_val.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let p_text = p_val.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let c_text = c_val.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let unchanged = c_elems.len().saturating_sub(added.len());

    let mut out = format!(
        "URL: {c_url} | Title: {c_title}\n\
         [Compact browser diff: {unchanged} unchanged elements omitted; +{add} / -{rem}. Pass `full: true` for full snapshot.]\n",
        add = added.len(),
        rem = removed.len(),
    );
    for line in removed.iter().take(40) {
        out.push_str("- ");
        out.push_str(line);
        out.push('\n');
    }
    for line in added.iter().take(80) {
        out.push_str("+ ");
        out.push_str(line);
        out.push('\n');
    }
    if p_text != c_text {
        out.push_str(&format!("Page text updated: {c_text}\n"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 重排或重复行不被集合差异吞掉() {
        let prev = "App: Test\n".to_string() + &"row\n".repeat(16) + "last";
        let current = "App: Test\nlast\n".to_string() + &"row\n".repeat(16);
        assert_eq!(diff_snapshot(&prev, &current), current);
    }

    fn make_snap(header: &str, items: &[&str]) -> String {
        let mut s = String::from(header);
        for item in items {
            s.push('\n');
            s.push_str(item);
        }
        s
    }

    #[test]
    fn 相同快照折成单行提示_支持强制全量() {
        let cache = ObservationCache::new();
        let snap = make_snap(
            "URL: https://example.com",
            &(1..=20)
                .map(|i| format!("[e{i}] button \"Item {i}\""))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert_eq!(cache.compact_text("s1", &snap, false), snap);
        let second = cache.compact_text("s1", &snap, false);
        assert!(second.contains("No UI change"), "{second}");
        let forced = cache.compact_text("s1", &snap, true);
        assert_eq!(forced, snap);
    }

    #[test]
    fn 少量元素变化输出增量_切页或大改输出全量() {
        let cache = ObservationCache::new();
        let base_lines: Vec<String> = (1..=20).map(|i| format!("[e{i}] button \"Item {i}\"")).collect();
        let snap1 = make_snap("URL: https://example.com", &base_lines.iter().map(String::as_str).collect::<Vec<_>>());
        let mut changed_lines = base_lines.clone();
        changed_lines[5] = "[e6] button \"Saved\"".into();
        let snap2 =
            make_snap("URL: https://example.com", &changed_lines.iter().map(String::as_str).collect::<Vec<_>>());

        let _ = cache.compact_text("s1", &snap1, false);
        let diff = cache.compact_text("s1", &snap2, false);
        assert!(diff.contains("Compact observation diff"), "{diff}");
        assert!(diff.contains("- [e6] button \"Item 6\""), "{diff}");
        assert!(diff.contains("+ [e6] button \"Saved\""), "{diff}");

        // 切页（头行变化）回退全量
        let snap3 =
            make_snap("URL: https://other.example.com", &changed_lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(cache.compact_text("s1", &snap3, false), snap3);
    }

    #[test]
    fn 连续相同截图去重_变化后重新放行() {
        let cache = ObservationCache::new();
        assert!(!cache.is_duplicate_image("s1", b"frame-1"));
        assert!(cache.is_duplicate_image("s1", b"frame-1"));
        assert!(!cache.is_duplicate_image("s1", b"frame-2"));
    }

    #[test]
    fn 浏览器换标签滚动和重新排序都返回完整观测() {
        let first = serde_json::json!({"tab_id":1,"url":"https://app.local/","elements":(1..=16).map(|n|n.to_string()).collect::<Vec<_>>(),"scroll":[0,0]});
        for k in ["tab_id", "scroll", "offset"] {
            let mut next = first.clone();
            next[k] = serde_json::json!(2);
            assert_eq!(diff_snapshot(&first.to_string(), &next.to_string()), next.to_string());
        }
        let mut next = first.clone();
        next["elements"].as_array_mut().unwrap().reverse();
        assert_eq!(diff_snapshot(&first.to_string(), &next.to_string()), next.to_string());
    }

    #[test]
    fn 浏览器单行_json_快照支持元素级语义增量() {
        let cache = ObservationCache::new();
        let elems1: Vec<String> = (1..=20).map(|i| format!("[e{i}] button \"Btn {i}\"")).collect();
        let mut elems2 = elems1.clone();
        elems2[3] = "[e4] button \"Submitted\"".into();
        let snap1 = serde_json::json!({
            "url": "https://app.local/form",
            "title": "Form",
            "elements": elems1,
            "element_count": 20,
            "text": "Fill out form"
        })
        .to_string();
        let snap2 = serde_json::json!({
            "url": "https://app.local/form",
            "title": "Form",
            "elements": elems2,
            "element_count": 20,
            "text": "Form saved!"
        })
        .to_string();

        assert_eq!(cache.compact_text("b1", &snap1, false), snap1);
        let diff = cache.compact_text("b1", &snap2, false);
        assert!(diff.contains("Compact browser diff"), "{diff}");
        assert!(diff.contains("- [e4] button \"Btn 4\""), "{diff}");
        assert!(diff.contains("+ [e4] button \"Submitted\""), "{diff}");
        assert!(diff.contains("Form saved!"), "{diff}");

        // URL 切换时退回全量
        let snap3 = serde_json::json!({
            "url": "https://app.local/done",
            "title": "Done",
            "elements": elems2,
            "element_count": 20,
            "text": "All done"
        })
        .to_string();
        assert_eq!(cache.compact_text("b1", &snap3, false), snap3);
    }
}
