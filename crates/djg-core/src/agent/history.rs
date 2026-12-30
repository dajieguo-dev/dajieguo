//! 工作流的请求投影。仅处理已经准入的上下文，不覆盖会话原文或工具附件。
use super::*;
use crate::message::Role;

/// 溢出后仅裁掉超长工具正文的中间部分。保留调用配对、图片和推理签名。
pub(super) fn prune_observations(messages: &mut [Message]) -> bool {
    let mut changed = false;
    for message in messages.iter_mut().filter(|m| m.role == Role::Tool) {
        for part in &mut message.parts {
            if let Part::Text { text } = part
                && let Some((start, _)) = text.char_indices().nth(4096)
                && text[start..].chars().nth(4096).is_some()
                && let Some((end, _)) = text.char_indices().rev().nth(1023)
            {
                text.replace_range(start..end, "\n[… middle of tool output omitted …]\n");
                changed = true;
            }
        }
    }
    changed
}

/// 只保留本回合原本可见、被新摘要覆盖的用户消息。不会重新打开更早的压缩历史。
pub(super) fn retain_users(session: &Session, messages: &mut Vec<Message>, floor: u64, budget: u64) {
    if !messages
        .first()
        .is_some_and(|m| m.provider_data.is_none() && m.text().starts_with(crate::session::COMPACTION_PREFIX))
    {
        return;
    }
    let mut remaining = budget.saturating_sub(compaction::estimate_tokens(messages)).min(4096);
    let mut earlier = Vec::new();
    session.with_events(|events| {
        let Some((cut, protected)) = events.iter().rev().find_map(|e| match &e.kind {
            EventKind::Compaction { first_kept_seq, protected_user_seq, .. } => {
                Some((*first_kept_seq, *protected_user_seq))
            }
            _ => None,
        }) else {
            return;
        };
        for event in events.iter().rev().skip_while(|e| e.seq >= cut).take_while(|e| e.seq >= floor) {
            if let EventKind::UserMessage { parts, injected: false, .. } = &event.kind
                && Some(event.seq) != protected
                && parts.iter().all(|p| matches!(p, Part::Text { .. }))
            {
                let cost = compaction::added_tokens(&event.kind);
                if cost > remaining {
                    break;
                }
                earlier.push(Message::user_parts(parts.clone()));
                remaining -= cost;
            }
        }
    });
    messages.splice(0..0, earlier.into_iter().rev());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn 摘要前只保留预算内用户原话_不恢复旧历史或注入消息_不重复保护项() {
        let h = Harness::builder(tokio::runtime::Handle::current()).build();
        let session = h.new_session(std::env::temp_dir()).unwrap();
        let user = |name: &str, injected| {
            session
                .append(EventKind::UserMessage {
                    parts: vec![Part::text(name)],
                    injected,
                    queued_id: None,
                    model: None,
                })
                .seq
        };
        user("old", false);
        let floor = user("first", false);
        user("system", true);
        user("second", false);
        let protected = user("protected", false);
        let kept = user("kept", false);
        session.append(EventKind::Compaction {
            summary: "summary".into(),
            first_kept_seq: kept,
            protected_user_seq: Some(protected),
            tokens_before: 0,
            tokens_after: None,
            native: None,
            pruned_outputs: Default::default(),
        });
        let mut projected = session.messages();
        retain_users(&session, &mut projected, floor, 0);
        assert_eq!(projected, session.messages());
        retain_users(&session, &mut projected, floor, 4096);
        assert_eq!(projected.len(), 5);
        assert_eq!(projected[0].text(), "first");
        assert_eq!(projected[1].text(), "second");
        assert_eq!(projected[3].text(), "protected");
        assert_eq!(projected[4].text(), "kept");
        assert_eq!(session.messages().len(), 3);
    }
}
