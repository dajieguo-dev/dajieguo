//! 本地轻量全文检索：中英文分词与 BM25 打分，供 MCP 延迟工具与技能目录检索共用（离线、零模型调用）。

use std::collections::{HashMap, HashSet};

/// 把字符串切成检索词项：英文按字母/数字及驼峰边界切分并小写化；非 ASCII 字符做单字 + 相邻双字切分，兼顾中英文检索。
pub(crate) fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        // 同时保留整词与驼峰子词，提高 `createPullRequest` / `pull_request` 命中率
        let lower = buf.to_ascii_lowercase();
        out.push(lower.clone());
        let mut part = String::new();
        for ch in buf.chars() {
            if ch.is_ascii_uppercase() && !part.is_empty() {
                let p = part.to_ascii_lowercase();
                if p != lower {
                    out.push(p);
                }
                part.clear();
            }
            part.push(ch);
        }
        if !part.is_empty() {
            let p = part.to_ascii_lowercase();
            if p != lower {
                out.push(p);
            }
        }
        buf.clear();
    };

    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        for &c in run.iter() {
            out.push(c.to_string());
        }
        for pair in run.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(pair[0]);
            s.push(pair[1]);
            out.push(s);
        }
        run.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_buf.push(ch);
        } else if !ch.is_ascii() && ch.is_alphanumeric() {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_run.push(ch.to_lowercase().next().unwrap_or(ch));
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
}

/// 对一组文档正文计算查询的 BM25 分数（k1=1.5, b=0.75）；未命中任何查询词项的文档得 0。
pub(crate) fn bm25_scores(documents: &[String], query: &str) -> Vec<f64> {
    if documents.is_empty() {
        return Vec::new();
    }
    let query_terms = tokenize(query.trim());
    let unique_query: HashSet<&str> = query_terms.iter().map(String::as_str).collect();
    if unique_query.is_empty() {
        return vec![0.0; documents.len()];
    }

    let docs: Vec<(usize, HashMap<String, usize>)> = documents
        .iter()
        .map(|text| {
            let terms = tokenize(text);
            let mut tf: HashMap<String, usize> = HashMap::new();
            for t in &terms {
                *tf.entry(t.clone()).or_insert(0) += 1;
            }
            (terms.len(), tf)
        })
        .collect();

    let n = documents.len() as f64;
    let avg_dl = (docs.iter().map(|(len, _)| *len as f64).sum::<f64>() / n).max(1.0);
    let df: HashMap<&str, usize> =
        unique_query.iter().map(|&qt| (qt, docs.iter().filter(|(_, tf)| tf.contains_key(qt)).count())).collect();

    const K1: f64 = 1.5;
    const B: f64 = 0.75;

    docs.iter()
        .map(|(len, tf)| {
            let dl = *len as f64;
            let mut score = 0.0;
            for &qt in &unique_query {
                let f = *tf.get(qt).unwrap_or(&0) as f64;
                if f > 0.0 {
                    let doc_freq = *df.get(qt).unwrap_or(&0) as f64;
                    let idf = ((n - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                    let denom = f + K1 * (1.0 - B + B * dl / avg_dl);
                    score += idf * (f * (K1 + 1.0) / denom);
                }
            }
            score
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_splits_camel_case_and_cjk_bigrams() {
        let tokens = tokenize("createPullRequest 生成周报");
        assert!(tokens.contains(&"createpullrequest".to_string()));
        assert!(tokens.contains(&"pull".to_string()));
        assert!(tokens.contains(&"生成".to_string()));
        assert!(tokens.contains(&"周报".to_string()));
    }

    #[test]
    fn bm25_ranks_relevant_documents_first() {
        let docs = vec![
            "office spreadsheet analysis excel formula".to_string(),
            "deploy docker container kubernetes".to_string(),
            "spreadsheet formula chart spreadsheet".to_string(),
        ];
        let scores = bm25_scores(&docs, "spreadsheet formula");
        assert_eq!(scores.len(), 3);
        assert_eq!(scores[1], 0.0);
        assert!(scores[0] > 0.0 && scores[2] > scores[0]);
        assert!(bm25_scores(&docs, "").iter().all(|s| *s == 0.0));
        assert!(bm25_scores(&[], "anything").is_empty());
    }
}
