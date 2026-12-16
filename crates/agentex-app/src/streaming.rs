//! Each session owns one receiver. A batch contains only deltas, optionally
//! followed by one control event, which ends the batch immediately.
use std::time::Duration;

use agentex_core::AgentEvent::{self, TextDelta, ThinkingDelta, ToolOutput};
use tokio::sync::mpsc::UnboundedReceiver;

pub const INTERVAL: Duration = Duration::from_millis(16);
const MAX_EVENTS: usize = 128;

pub fn is_delta(event: &AgentEvent) -> bool {
    matches!(event, TextDelta(_) | ThinkingDelta(_) | ToolOutput { .. })
}

fn append(batch: &mut Vec<AgentEvent>, event: AgentEvent) {
    match (batch.last_mut(), &event) {
        (Some(TextDelta(a)), TextDelta(b)) | (Some(ThinkingDelta(a)), ThinkingDelta(b)) => {
            a.push_str(b)
        }
        (
            Some(ToolOutput { id, text }),
            ToolOutput {
                id: next,
                text: more,
            },
        ) if id == next => {
            text.push_str(more);
        }
        _ => batch.push(event),
    }
}

pub async fn receive<F: Future<Output = ()>>(
    rx: &mut UnboundedReceiver<AgentEvent>,
    timer: impl FnOnce() -> F,
) -> Option<Vec<AgentEvent>> {
    let first = rx.recv().await?;
    let streaming = is_delta(&first);
    let mut batch = vec![first];
    if streaming {
        // One deadline from the first delta, never reset by later arrivals.
        let deadline = timer();
        tokio::pin!(deadline);
        for _ in 1..MAX_EVENTS {
            let event = tokio::select! {
                biased;
                _ = &mut deadline => break,
                event = rx.recv() => event,
            };
            let Some(event) = event else { break };
            if !is_delta(&event) {
                batch.push(event);
                break;
            }
            append(&mut batch, event);
        }
    }
    Some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentex_core::AgentEvent::{Error, PermissionRequest, TurnEnded};
    use futures::{FutureExt, future::pending};
    use tokio::sync::{mpsc, oneshot};

    // A control, full batch or closed channel must complete in one poll
    // even if the timer never fires.
    fn immediate(rx: &mut UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        receive(rx, pending)
            .now_or_never()
            .expect("waited for timer")
            .unwrap()
    }

    fn output(id: &str, text: &str) -> AgentEvent {
        ToolOutput {
            id: id.into(),
            text: text.into(),
        }
    }

    #[test]
    fn merges_only_adjacent_compatible_deltas_and_flushes_on_close() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for event in [
            TextDelta("a".into()),
            TextDelta("β".into()),
            ThinkingDelta("c".into()),
            ThinkingDelta("d".into()),
            output("1", "e"),
            output("1", "f"),
            output("2", "g"),
            output("1", "h"),
            TextDelta("i".into()),
        ] {
            tx.send(event).unwrap();
        }
        drop(tx);
        assert!(matches!(immediate(&mut rx).as_slice(),
            [TextDelta(a), ThinkingDelta(b), ToolOutput { id, text },
             ToolOutput { id: other, text: g }, ToolOutput { id: last, text: h }, TextDelta(i)]
            if a == "aβ" && b == "cd" && id == "1" && text == "ef" &&
               other == "2" && g == "g" && last == "1" && h == "h" && i == "i"));
        assert!(receive(&mut rx, pending).now_or_never().unwrap().is_none());
    }

    #[test]
    fn interleaved_chats_flush_independently_and_keep_approval_reply() {
        let (a, mut first) = mpsc::unbounded_channel();
        let (b, mut second) = mpsc::unbounded_channel();
        a.send(TextDelta("before".into())).unwrap();
        let mut batch = std::pin::pin!(receive(&mut first, pending));
        assert!(batch.as_mut().now_or_never().is_none());

        b.send(TextDelta("other".into())).unwrap();
        b.send(Error("failed".into())).unwrap();
        b.send(TurnEnded).unwrap();
        assert!(
            matches!(immediate(&mut second).as_slice(), [TextDelta(t), Error(_)] if t == "other")
        );
        assert!(matches!(immediate(&mut second).as_slice(), [TurnEnded]));

        let (reply, mut answer) = oneshot::channel();
        a.send(PermissionRequest {
            tool: "bash".into(),
            summary: "test".into(),
            diff: None,
            allow_always: false,
            project_rules: vec![],
            reply,
        })
        .unwrap();
        let mut events = batch.now_or_never().unwrap().unwrap();
        let Some(PermissionRequest {
            reply,
            allow_always: false,
            ..
        }) = events.pop()
        else {
            panic!("missing approval");
        };
        assert!(matches!(events.as_slice(), [TextDelta(t)] if t == "before"));
        reply.send(agentex_core::Decision::Allow).unwrap();
        assert_eq!(answer.try_recv().unwrap(), agentex_core::Decision::Allow);
    }

    #[test]
    fn bounds_input_count_even_when_every_delta_merges() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for _ in 0..=MAX_EVENTS {
            tx.send(TextDelta("x".into())).unwrap();
        }
        tx.send(TurnEnded).unwrap();
        assert!(matches!(immediate(&mut rx).as_slice(), [TextDelta(t)] if t.len() == MAX_EVENTS));
        assert!(matches!(immediate(&mut rx).as_slice(), [TextDelta(t), TurnEnded] if t == "x"));
    }

    #[test]
    fn deadline_flushes_an_open_stream_without_another_event() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (tick, deadline) = oneshot::channel();
        tx.send(TextDelta("a".into())).unwrap();
        let mut batch = std::pin::pin!(receive(&mut rx, || async { deadline.await.unwrap() }));
        assert!(batch.as_mut().now_or_never().is_none());
        tx.send(TextDelta("b".into())).unwrap();
        assert!(batch.as_mut().now_or_never().is_none());
        tick.send(()).unwrap();
        assert!(
            matches!(batch.now_or_never().unwrap().unwrap().as_slice(), [TextDelta(t)] if t == "ab")
        );
    }
}
