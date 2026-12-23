//! A connection's reader keeps draining the UI during slow RPCs. Both
//! futures run in one task. The lock only protects synchronous queue edits.
use super::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Mutex,
};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Inbox {
    pending: Mutex<Pending>,
    wake: Notify,
}

#[derive(Default)]
struct Pending {
    serial: u64,
    closed: bool,
    controls: VecDeque<(u64, Request)>,
    lanes: HashMap<Id, Lane>,
    order: VecDeque<Id>,
    writing: Option<(Id, usize, usize)>,
}

#[derive(Default)]
struct Lane {
    data: VecDeque<(u64, Request)>,
    bytes: usize,
    count: usize,
    paused: bool,
}

pub(super) fn input(req: &Request) -> Option<(&Id, usize)> {
    match req {
        Request::Input(id, b) | Request::Pointer(id, b) | Request::AutomaticInput(id, b) => {
            Some((id, b.len()))
        }
        Request::Paste(id, text) => Some((id, text.len())),
        Request::FocusReport(id, _) => Some((id, 3)),
        _ => None,
    }
}

fn motion(req: &Request) -> Option<&[u8]> {
    let Request::Pointer(_, data) = req else {
        return None;
    };
    if !req.is_motion() {
        return None;
    }
    // Include button and modifier bits in both SGR and legacy reports.
    if data.starts_with(b"\x1b[M") {
        data.get(..4)
    } else {
        data.split(|b| *b == b';').next()
    }
}

fn target(req: &Request) -> Option<&Id> {
    use Request::*;
    match req {
        Attach(p, _)
        | Detach(p)
        | Visibility(p, _)
        | Focus(p)
        | Resize(p, _)
        | Seen(p, _)
        | Rename(Target::Pane(p), _)
        | Create(_, Creation::Tab(_, Some(p)) | Creation::Split(p, _)) => Some(p),
        _ => None,
    }
}

fn barrier(req: &Request, id: &Id) -> bool {
    use Request::*;
    match req {
        Close { expected, .. } => expected.contains(id),
        _ => target(req) == Some(id),
    }
}

impl Pending {
    fn push(&mut self, req: Request) -> Result<Option<Event>, Box<Request>> {
        self.serial += 1;
        let n = self.serial;
        let Some((id, size)) = input(&req) else {
            if self.controls.len() >= INPUT_REQUESTS {
                return Err(Box::new(req));
            }
            self.controls.push_back((n, req));
            return Ok(None);
        };
        let id = id.clone();
        if size > INPUT_BYTES {
            return Ok(Some(Event::InputRejected(id, "Input queue full".into())));
        }
        let lane = self.lanes.entry(id.clone()).or_default();
        let replace = motion(&req).is_some_and(|code| {
            lane.data
                .back()
                .is_some_and(|(last, r)| *last + 1 == n && motion(r) == Some(code))
        });
        let previous = if replace {
            input(&lane.data.back().unwrap().1).unwrap().1
        } else {
            0
        };
        if (!replace && lane.count == INPUT_REQUESTS)
            || size > INPUT_BYTES - (lane.bytes - previous)
        {
            return Ok(Some(Event::InputRejected(id, "Input queue full".into())));
        }
        if replace {
            lane.data.pop_back();
        } else {
            lane.count += 1;
            if lane.data.is_empty() {
                self.order.push_back(id.clone());
            }
        }
        lane.bytes = lane.bytes - previous + size;
        lane.data.push_back((n, req));
        if !lane.paused && (lane.count >= INPUT_REQUESTS / 2 || lane.bytes >= INPUT_BYTES / 2) {
            lane.paused = true;
            return Ok(Some(Event::InputBlocked(id, true)));
        }
        Ok(None)
    }

    fn pop(&mut self) -> Option<Request> {
        // A blocked hide or close must not hold up another pane's
        // attachment. Preserve order for all targets of a skipped control.
        let mut blocked = HashSet::new();
        let mut next = None;
        for (i, (seq, req)) in self.controls.iter().enumerate() {
            let waits = |id: &Id| {
                blocked.contains(id)
                    || self
                        .lanes
                        .get(id)
                        .is_some_and(|lane| lane.data.front().is_some_and(|(n, _)| n < seq))
            };
            match req {
                Request::Close { expected, .. } if expected.iter().any(waits) => {
                    blocked.extend(expected)
                }
                _ if target(req).is_some_and(waits) => {
                    blocked.insert(target(req).unwrap());
                }
                _ => {
                    next = Some(i);
                    break;
                }
            }
        }
        if let Some(i) = next {
            return self.controls.remove(i).map(|(_, r)| r);
        }
        let index = self.order.iter().position(|id| {
            let n = self.lanes[id].data[0].0;
            !self
                .controls
                .iter()
                .take_while(|(i, _)| *i < n)
                .any(|(_, r)| barrier(r, id))
        })?;
        let id = self.order.remove(index)?;
        let lane = self.lanes.get_mut(&id)?;
        let (mut seq, mut req) = lane.data.pop_front()?;
        // terminal.write is unordered on Rex. Batch consecutive text on
        // the wire, retaining each original request's charge until completion.
        // Paste delimiters need independent acknowledgements.
        let mut count = 1;
        if let Request::Input(_, data) = &mut req
            && !matches!(data.as_slice(), b"\x1b[200~" | b"\x1b[201~")
        {
            while let Some((n, Request::Input(_, more))) = lane.data.front()
                && *n == seq + 1
                && data.len() + more.len() <= 8192
                && !matches!(more.as_slice(), b"\x1b[200~" | b"\x1b[201~")
            {
                data.extend_from_slice(more);
                seq = *n;
                count += 1;
                lane.data.pop_front();
            }
        }
        if !lane.data.is_empty() {
            self.order.push_back(id.clone());
        }
        self.writing = Some((id, input(&req)?.1, count));
        Some(req)
    }

    fn complete(&mut self) -> Option<Event> {
        let (id, size, count) = self.writing.take()?;
        let lane = self.lanes.get_mut(&id)?;
        lane.count -= count;
        lane.bytes -= size;
        let resume = lane.paused && lane.count < INPUT_REQUESTS / 4 && lane.bytes < INPUT_BYTES / 4;
        if resume {
            lane.paused = false;
        }
        if lane.count == 0 {
            self.lanes.remove(&id);
        }
        resume.then_some(Event::InputBlocked(id, false))
    }

    fn discard(&mut self, mut keep: impl FnMut(&Id) -> bool) -> Vec<Event> {
        let mut notices = Vec::new();
        self.lanes.retain(|id, lane| {
            if keep(id) {
                return true;
            }
            if lane.count != 0 {
                notices.push(Event::InputRejected(
                    id.clone(),
                    "Pane unavailable, check pending input".into(),
                ));
            }
            if lane.paused {
                notices.push(Event::InputBlocked(id.clone(), false));
            }
            false
        });
        self.order.retain(|id| self.lanes.contains_key(id));
        self.writing
            .take_if(|(id, _, _)| !self.lanes.contains_key(id));
        notices
    }
}

impl Inbox {
    pub fn push(&self, req: Request) -> Result<Option<Event>, Box<Request>> {
        let result = self.pending.lock().unwrap().push(req);
        self.wake.notify_one();
        result
    }
    pub fn writing(&self) -> bool {
        self.pending.lock().unwrap().writing.is_some()
    }
    pub fn close(&self) {
        self.pending.lock().unwrap().closed = true;
        self.wake.notify_one();
    }
    pub async fn recv(&self) -> Option<Request> {
        loop {
            {
                let mut queue = self.pending.lock().unwrap();
                if let Some(req) = queue.pop() {
                    return Some(req);
                }
                if queue.closed {
                    return None;
                }
            }
            self.wake.notified().await;
        }
    }

    pub async fn complete(&self, tx: &Sender<Event>) -> anyhow::Result<()> {
        let notice = self.pending.lock().unwrap().complete();
        if let Some(event) = notice {
            tx.send(event).await?;
        }
        Ok(())
    }

    pub async fn discard(
        &self,
        tx: &Sender<Event>,
        keep: impl FnMut(&Id) -> bool,
    ) -> anyhow::Result<()> {
        let notices = self.pending.lock().unwrap().discard(keep);
        for event in notices {
            tx.send(event).await?;
        }
        Ok(())
    }

    pub fn controls(self) -> impl Iterator<Item = Request> {
        self.pending
            .into_inner()
            .unwrap()
            .controls
            .into_iter()
            .map(|(_, r)| r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pane(name: &str) -> Id {
        Id::new("host", name)
    }

    #[test]
    fn count_pressure_includes_outstanding_write_and_clears_on_loss() {
        let mut q = Pending::default();
        let p = pane("a");
        for n in 1..=INPUT_REQUESTS {
            let event = q.push(Request::FocusReport(p.clone(), true)).unwrap();
            if n == INPUT_REQUESTS / 2 {
                assert!(matches!(event, Some(Event::InputBlocked(_, true))))
            } else {
                assert!(event.is_none())
            }
        }
        q.pop().unwrap();
        assert!(matches!(
            q.push(Request::FocusReport(p.clone(), false)),
            Ok(Some(Event::InputRejected(..)))
        ));
        assert!(matches!(
            q.discard(|_| false).as_slice(),
            [Event::InputRejected(..), Event::InputBlocked(_, false)]
        ));
        assert!(q.pop().is_none() && q.complete().is_none());
    }

    #[test]
    fn byte_pressure_resumes_only_below_quarter() {
        let mut q = Pending::default();
        let p = pane("a");
        for n in 1..=4 {
            let event = q
                .push(Request::AutomaticInput(p.clone(), vec![0; INPUT_BYTES / 4]))
                .unwrap();
            assert_eq!(matches!(event, Some(Event::InputBlocked(_, true))), n == 2);
        }
        assert!(matches!(
            q.push(Request::Input(p.clone(), vec![0])),
            Ok(Some(Event::InputRejected(..)))
        ));
        for n in 1..=4 {
            q.pop().unwrap();
            assert_eq!(
                matches!(q.complete(), Some(Event::InputBlocked(_, false))),
                n == 4
            );
        }
    }

    #[test]
    fn controls_bypass_other_panes_and_motion_preserves_buttons() {
        let mut q = Pending::default();
        let a = pane("a");
        let b = pane("b");
        for code in [32, 32, 33, 0, 35] {
            q.push(Request::Pointer(
                a.clone(),
                format!("\x1b[<{code};5;3M").into_bytes(),
            ))
            .unwrap();
        }
        q.push(Request::Detach(a.clone())).unwrap();
        q.push(Request::Focus(a.clone())).unwrap();
        q.push(Request::Focus(b.clone())).unwrap();
        assert!(matches!(q.pop(),Some(Request::Focus(id)) if id==b));
        for code in [32, 33, 0, 35] {
            assert!(
                matches!(q.pop(),Some(Request::Pointer(_,b)) if b==format!("\x1b[<{code};5;3M").as_bytes())
            );
            q.complete();
        }
        assert!(matches!(q.pop(), Some(Request::Detach(_))));
        assert!(matches!(q.pop(),Some(Request::Focus(id)) if id==a));
    }

    #[test]
    fn text_batch_keeps_paste_boundaries_and_rotates_between_panes() {
        let mut q = Pending::default();
        for text in ["a", "b", "\x1b[200~", "c", "d", "\x1b[201~"] {
            q.push(Request::Input(pane("a"), text.as_bytes().to_vec()))
                .unwrap();
        }
        q.push(Request::Input(pane("b"), vec![42])).unwrap();
        for text in ["ab", "*", "\x1b[200~", "cd", "\x1b[201~"] {
            assert!(matches!(q.pop(),Some(Request::Input(_,b)) if b==text.as_bytes()));
            q.complete();
        }
        assert!(q.lanes.is_empty());
    }
}
