//! What the connections of a session share.
//!
//! Every session has a command window ([`Seq`]). A normal session that
//! negotiated MaxConnections above 1 is also a [`Session`]: initiators may
//! add connections to it (MC/S, RFC 7143 section 4.2.3), which then share
//! the command window and the session's parameters, while each command, its
//! data and its status stay on the connection that carried it. Task
//! management on any connection reaches the tasks of all of them, and at
//! ErrorRecoveryLevel 0 a connection that ends without a logout while it
//! has tasks ends the whole session, so that the initiator logs in again
//! (session reinstatement) rather than waiting for the tasks the connection
//! took with it.
//!
//! Sessions of one connection, the default, keep no shared state beyond
//! their [`Seq`].

use crate::params::Params;
use crate::{debug, info, warn, Target};
use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long a login that replaces a session waits for the old session's
/// commands to finish.
const REINSTATE_WAIT: Duration = Duration::from_secs(5);

/// What to do with a request, by its CmdSN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sn {
    /// Carry it out.
    Take,
    /// Ignore it: a duplicate, or outside the window.
    Ignore,
    /// Task management aborted it before it arrived: a SCSI command is
    /// dropped (other requests are not tasks, and are carried out).
    Aborted,
}

/// Command sequence numbers, shared by the readers and writers of a
/// session's connections.
pub(crate) struct Seq {
    exp_cmd_sn: AtomicU32,
    window: u32,
    /// Commands handed to the worker pools and not finished yet. They use up
    /// the command window, which keeps the work queued per session bounded.
    pub running: AtomicU32,
    /// For a session of several connections, where commands arrive out of
    /// order. `None` with one connection: there a gap means the initiator
    /// skipped numbers, and ExpCmdSN moves past it rather than stall.
    gaps: Option<Mutex<Gaps>>,
}

#[derive(Default)]
struct Gaps {
    /// The CmdSNs above ExpCmdSN that have arrived.
    arrived: HashSet<u32>,
    /// Task management that aborts every task and waits for the commands
    /// sent before it (RFC 7143 section 4.2.3.3): its CmdSN, and the fence
    /// of its response. Commands below that CmdSN that arrive meanwhile are
    /// aborted.
    aborts: Vec<(u32, Arc<Fence>)>,
}

impl Seq {
    /// A window of `window` commands from `exp_cmd_sn`; `gaps` for a
    /// session of several connections.
    pub fn new(exp_cmd_sn: u32, window: u32, gaps: bool) -> Seq {
        Seq {
            exp_cmd_sn: AtomicU32::new(exp_cmd_sn),
            window,
            running: AtomicU32::new(0),
            gaps: gaps.then(|| Mutex::new(Gaps::default())),
        }
    }

    pub fn exp(&self) -> u32 {
        self.exp_cmd_sn.load(Ordering::Acquire)
    }

    pub fn window(&self) -> u32 {
        self.window
    }

    /// Whether commands may arrive out of order (several connections).
    pub fn gaps(&self) -> bool {
        self.gaps.is_some()
    }

    /// MaxCmdSN to advertise. ExpCmdSN - 1 closes the window. Initiators
    /// ignore a MaxCmdSN lower than one they have seen, so a smaller value
    /// only stops the window from growing.
    pub fn max(&self) -> u32 {
        let free = self.window.saturating_sub(self.running.load(Ordering::Acquire));
        self.exp().wrapping_add(free).wrapping_sub(1)
    }

    /// Whether `cmd_sn` lies in [ExpCmdSN, ExpCmdSN + window).
    pub fn in_window(&self, cmd_sn: u32) -> bool {
        cmd_sn.wrapping_sub(self.exp()) < self.window
    }

    /// Takes the CmdSN of a non-immediate request: [`Sn::Ignore`] when it
    /// lies below ExpCmdSN (a duplicate) or beyond the window, or, with
    /// several connections, has arrived already.
    pub fn accept(&self, cmd_sn: u32) -> Sn {
        let Some(gaps) = &self.gaps else {
            let exp = self.exp();
            let ahead = cmd_sn.wrapping_sub(exp);
            if ahead >= self.window {
                return Sn::Ignore;
            }
            if ahead != 0 {
                debug!("CmdSN {} while expecting {}", cmd_sn, exp);
            }
            self.exp_cmd_sn.store(cmd_sn.wrapping_add(1), Ordering::Release);
            return Sn::Take;
        };
        let mut g = lock(gaps);
        let exp = self.exp();
        let ahead = cmd_sn.wrapping_sub(exp);
        if ahead >= self.window || (ahead != 0 && !g.arrived.insert(cmd_sn)) {
            return Sn::Ignore;
        }
        let aborted = g.aborts.iter().any(|(below, _)| below.wrapping_sub(exp) > ahead);
        let mut done = Vec::new();
        if ahead == 0 {
            let mut next = exp.wrapping_add(1);
            while g.arrived.remove(&next) {
                next = next.wrapping_add(1);
            }
            self.exp_cmd_sn.store(next, Ordering::Release);
            // Task management whose commands have all arrived may answer.
            let reached = next.wrapping_sub(exp);
            g.aborts.retain(|(below, fence)| {
                let all_in = below.wrapping_sub(exp) <= reached;
                if all_in {
                    done.push(fence.clone());
                }
                !all_in
            });
        }
        drop(g);
        for fence in done {
            fence.release();
        }
        if aborted {
            Sn::Aborted
        } else {
            Sn::Take
        }
    }

    /// With several connections, makes `fence` wait for the commands sent
    /// before `cmd_sn` that have not arrived yet, and aborts them as they
    /// come: task management that aborts every task does this for the
    /// tasks sent before it.
    pub fn abort_below(&self, cmd_sn: u32, fence: &Arc<Fence>) {
        let Some(gaps) = &self.gaps else { return };
        let mut g = lock(gaps);
        let ahead = cmd_sn.wrapping_sub(self.exp());
        if ahead == 0 || ahead > self.window {
            return; // nothing missing
        }
        fence.hold();
        g.aborts.push((cmd_sn, fence.clone()));
    }

    /// Forgets the task management waiting for commands, when the session
    /// ends: nothing will answer it.
    pub fn cancel_aborts(&self) {
        if let Some(gaps) = &self.gaps {
            let aborts = std::mem::take(&mut lock(gaps).aborts);
            drop(aborts);
        }
    }
}

/// The commands of one connection that run on the worker pools, and, in a
/// session of several connections, its writes that wait for Data-Out, with
/// what task management did to them.
#[derive(Default)]
pub(crate) struct Running {
    pub tasks: Mutex<Tasks>,
    /// Set when task management on another connection aborted writes of
    /// this one that wait for Data-Out ([`Tasks::doomed`]); the connection's
    /// reader then drops them.
    pub doomed: AtomicBool,
}

impl Running {
    pub fn lock(&self) -> MutexGuard<'_, Tasks> {
        lock(&self.tasks)
    }

    /// Waits, up to `limit`, until none of the commands run any more.
    /// Returns false if some still do.
    pub fn wait_finished(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self.lock().running.is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[derive(Default)]
pub(crate) struct Tasks {
    /// Commands on the pool by ITT. The flag is set when a task management
    /// function aborts the command: its response is then dropped.
    pub running: HashMap<u32, bool>,
    /// Task management responses that wait for some of the commands in
    /// `running` to finish.
    deferred: Vec<Deferred>,
    /// Writes waiting for Data-Out, in a session of several connections,
    /// where task management on another connection may abort them.
    pub waiting: HashSet<u32>,
    /// Writes taken from `waiting` because another connection aborted
    /// them; the connection's reader drops them.
    pub doomed: HashSet<u32>,
}

/// A task management response that waits for the commands it aborted,
/// which may run for several connections. It goes out once every
/// connection's aborted commands have finished, and once the function has
/// been applied (the hold taken by [`Fence::new`]).
pub(crate) struct Fence {
    holds: AtomicU32,
    respond: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Fence {
    /// A fence with one hold, for the code applying the function, which
    /// lets go of it with [`Fence::release`] when the response may wait.
    pub fn new(respond: impl FnOnce() + Send + 'static) -> Arc<Fence> {
        Arc::new(Fence { holds: AtomicU32::new(1), respond: Mutex::new(Some(Box::new(respond))) })
    }

    /// Whether some aborted commands still run, or have yet to arrive.
    pub fn waits(&self) -> bool {
        self.holds.load(Ordering::Acquire) > 1
    }

    fn hold(&self) {
        self.holds.fetch_add(1, Ordering::AcqRel);
    }

    /// Lets go of a hold; the last one sends the response.
    pub fn release(&self) {
        if self.holds.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(respond) = lock(&self.respond).take() {
                respond();
            }
        }
    }
}

/// A fence waiting for some of a connection's commands.
struct Deferred {
    fence: Arc<Fence>,
    /// The aborted commands still running.
    left: Vec<u32>,
}

impl Tasks {
    /// Marks the running commands among `itts` aborted. If any of them is
    /// still running, `fence` waits until they have all finished, and true
    /// is returned.
    pub fn abort(&mut self, itts: impl IntoIterator<Item = u32>, fence: &Arc<Fence>) -> bool {
        let mut left = Vec::new();
        for itt in itts {
            if let Some(aborted) = self.running.get_mut(&itt) {
                *aborted = true;
                left.push(itt);
            }
        }
        if left.is_empty() {
            return false;
        }
        fence.hold();
        self.deferred.push(Deferred { fence: fence.clone(), left });
        true
    }

    /// Marks every running command aborted, and dooms every write waiting
    /// for Data-Out; `fence` waits for the running ones. Returns whether
    /// writes were doomed.
    pub fn abort_all(&mut self, fence: &Arc<Fence>) -> bool {
        let running: Vec<u32> = self.running.keys().copied().collect();
        self.abort(running, fence);
        let doomed = !self.waiting.is_empty();
        let waiting = std::mem::take(&mut self.waiting);
        self.doomed.extend(waiting);
        doomed
    }

    /// Forgets a finished command; returns whether it was aborted, and the
    /// fences that waited for it last, to release once the lock is let go.
    pub fn finished(&mut self, itt: u32) -> (bool, Vec<Arc<Fence>>) {
        let aborted = self.running.remove(&itt).unwrap_or(false);
        let mut ready = Vec::new();
        if aborted {
            self.deferred.retain_mut(|d| {
                d.left.retain(|&i| i != itt);
                if d.left.is_empty() {
                    ready.push(d.fence.clone());
                }
                !d.left.is_empty()
            });
        }
        (aborted, ready)
    }
}

/// A normal session that may have several connections.
pub(crate) struct Session {
    pub tsih: u16,
    pub initiator: String,
    pub isid: [u8; 6],
    /// The values the leading connection negotiated. An added connection
    /// uses them with the MaxRecvDataSegmentLength it declared.
    pub params: Params,
    pub seq: Arc<Seq>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    members: Vec<Member>,
    next_id: u64,
    /// No connection may join any more, and the ones in it are closing.
    ended: bool,
}

/// A connection of the session, from the end of its login.
struct Member {
    id: u64,
    cid: u16,
    /// Set once the connection is in the full feature phase.
    link: Option<Link>,
    /// Set when the connection was logged out, so that its end does not
    /// end the session.
    logged_out: Arc<AtomicBool>,
}

struct Link {
    stream: TcpStream,
    running: Arc<Running>,
}

impl Member {
    /// Closes the connection, as a logout does.
    fn close(&self) {
        self.logged_out.store(true, Ordering::Release);
        if let Some(l) = &self.link {
            let _ = l.stream.shutdown(Shutdown::Both);
        }
    }
}

impl Session {
    /// Why a connection may not join the session, as a login status detail
    /// and a reason for the log.
    pub fn may_join(&self, isid: &[u8; 6], cid: u16) -> Result<(), (u8, &'static str)> {
        let st = lock(&self.state);
        if st.ended {
            Err((0x0a, "the session has ended"))
        } else if &self.isid != isid {
            Err((0x0a, "the session has another ISID"))
        } else if !st.members.iter().any(|m| m.cid == cid) && st.members.len() >= self.params.max_connections as usize {
            Err((0x06, "the session has all its connections"))
        } else {
            Ok(())
        }
    }

    /// Takes a place for connection `cid`, at the end of its login. A
    /// connection with the same CID is logged out (connection
    /// reinstatement). Returns the login status detail on failure.
    pub fn join(self: &Arc<Self>, target: &Arc<Target>, cid: u16) -> Result<Membership, u8> {
        let mut st = lock(&self.state);
        if st.ended {
            return Err(0x0a);
        }
        if let Some(i) = st.members.iter().position(|m| m.cid == cid) {
            info!("connection {} of session TSIH {} logs in again: closing the old one", cid, self.tsih);
            st.members.remove(i).close();
        }
        if st.members.len() >= self.params.max_connections as usize {
            return Err(0x06);
        }
        Ok(self.add(&mut st, target, cid))
    }

    fn add(self: &Arc<Self>, st: &mut State, target: &Arc<Target>, cid: u16) -> Membership {
        let id = st.next_id;
        st.next_id += 1;
        let logged_out = Arc::new(AtomicBool::new(false));
        st.members.push(Member { id, cid, link: None, logged_out: logged_out.clone() });
        Membership { target: target.clone(), session: self.clone(), id, cid, logged_out }
    }

    /// Ends the session: closes every connection but `keep`'s (the one
    /// whose logout ends it, which closes after the response). Later calls
    /// do nothing. The session leaves the target's sessions once its
    /// connections' threads have ended, which may take a while: on Windows,
    /// closing a socket does not wake a read waiting on it in another
    /// thread, so those threads end when the initiator closes its side.
    pub fn end(&self, keep: Option<u64>, why: &str) {
        let mut st = lock(&self.state);
        if st.ended {
            return;
        }
        st.ended = true;
        info!(
            "session TSIH {} of {} ends ({}): closing its {} connection(s)",
            self.tsih,
            self.initiator,
            why,
            st.members.len()
        );
        for m in st.members.iter().filter(|m| Some(m.id) != keep) {
            m.close();
        }
        self.seq.cancel_aborts();
    }

    /// Closes connection `cid` for a logout sent on another connection.
    /// Returns false if no such connection is in the full feature phase.
    pub fn close_connection(&self, cid: u16) -> bool {
        let st = lock(&self.state);
        match st.members.iter().find(|m| m.cid == cid && m.link.is_some()) {
            Some(m) => {
                info!("closing connection {} of session TSIH {} for a logout on another connection", cid, self.tsih);
                m.close();
                true
            }
            None => false,
        }
    }

    /// Connections in the session, logins in progress included.
    pub fn connections(&self) -> usize {
        lock(&self.state).members.len()
    }

    /// The tasks of the other connections in the full feature phase.
    pub fn others(&self, id: u64) -> Vec<Arc<Running>> {
        let st = lock(&self.state);
        st.members.iter().filter(|m| m.id != id).filter_map(|m| m.link.as_ref().map(|l| l.running.clone())).collect()
    }

    /// Whether commands of the session's connections still run on the
    /// worker pools.
    pub fn commands_running(&self) -> bool {
        let running: Vec<Arc<Running>> =
            lock(&self.state).members.iter().filter_map(|m| m.link.as_ref().map(|l| l.running.clone())).collect();
        running.iter().any(|r| !r.lock().running.is_empty())
    }
}

/// A connection's place in a [`Session`]. Dropping it takes the
/// connection out; if the connection was not logged out (or found idle as
/// it closed), that ends the session (ErrorRecoveryLevel 0).
pub(crate) struct Membership {
    target: Arc<Target>,
    session: Arc<Session>,
    id: u64,
    cid: u16,
    logged_out: Arc<AtomicBool>,
}

impl Membership {
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Set when the connection is logged out; see [`Member::logged_out`].
    pub fn logged_out(&self) -> &Arc<AtomicBool> {
        &self.logged_out
    }

    /// The connection enters the full feature phase. Returns false if the
    /// session ended meanwhile, or the connection was replaced.
    pub fn attach(&self, stream: TcpStream, running: Arc<Running>) -> bool {
        let mut st = lock(&self.session.state);
        if st.ended {
            return false;
        }
        match st.members.iter_mut().find(|m| m.id == self.id) {
            Some(m) => {
                m.link = Some(Link { stream, running });
                true
            }
            None => false,
        }
    }

    /// Ends the session unless the connection was logged out.
    pub fn end_unless_logged_out(&self) {
        if !self.logged_out.load(Ordering::Acquire) {
            self.session.end(None, &format!("connection {} closed without a logout", self.cid));
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.end_unless_logged_out();
        let mut sessions = lock(&self.target.sessions);
        let mut st = lock(&self.session.state);
        st.members.retain(|m| m.id != self.id);
        if st.members.is_empty() {
            st.ended = true;
            if sessions.get(&self.session.tsih).is_some_and(|s| Arc::ptr_eq(s, &self.session)) {
                sessions.remove(&self.session.tsih);
                debug!("session TSIH {} has no connections left", self.session.tsih);
            }
        }
    }
}

impl Target {
    /// The session with `tsih` that connections may join.
    pub(crate) fn session(&self, tsih: u16) -> Option<Arc<Session>> {
        lock(&self.sessions).get(&tsih).cloned()
    }

    /// Registers a new session of several connections, with its leading
    /// connection `cid` in it.
    pub(crate) fn open_session(
        self: &Arc<Self>,
        tsih: u16,
        initiator: String,
        isid: [u8; 6],
        params: Params,
        seq: Seq,
        cid: u16,
    ) -> Membership {
        let session = Arc::new(Session {
            tsih,
            initiator,
            isid,
            params,
            seq: Arc::new(seq),
            state: Mutex::new(State::default()),
        });
        let mut sessions = lock(&self.sessions);
        let membership = session.add(&mut lock(&session.state), self, cid);
        sessions.insert(tsih, session);
        membership
    }

    /// A new session of `initiator` with `isid` replaces any open one with
    /// the same names (session reinstatement, RFC 7143 section 6.3.5):
    /// ends it, and waits a little for its commands to finish, so that
    /// none of them changes the disk after the new session has started.
    pub(crate) fn reinstate(&self, initiator: &str, isid: &[u8; 6]) {
        let old: Vec<Arc<Session>> =
            lock(&self.sessions).values().filter(|s| s.initiator == initiator && &s.isid == isid).cloned().collect();
        for s in old {
            s.end(None, "a new login replaces it");
            let deadline = Instant::now() + REINSTATE_WAIT;
            while s.commands_running() {
                if Instant::now() >= deadline {
                    warn!("session TSIH {} still has commands running; the new session starts anyway", s.tsih);
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_connection_jumps_over_gaps() {
        let s = Seq::new(10, 8, false);
        assert_eq!(s.accept(10), Sn::Take);
        assert_eq!(s.accept(12), Sn::Take, "a gap: the initiator skipped 11");
        assert_eq!(s.exp(), 13);
        assert_eq!(s.accept(11), Sn::Ignore, "below ExpCmdSN");
        assert_eq!(s.accept(13 + 8), Sn::Ignore, "beyond the window");
    }

    #[test]
    fn several_connections_wait_for_gaps_to_fill() {
        let s = Seq::new(10, 8, true);
        assert_eq!(s.accept(12), Sn::Take);
        assert_eq!(s.accept(11), Sn::Take);
        assert_eq!(s.exp(), 10, "10 has not arrived");
        assert_eq!(s.accept(12), Sn::Ignore, "a duplicate above ExpCmdSN");
        assert_eq!(s.accept(10), Sn::Take);
        assert_eq!(s.exp(), 13);
        assert_eq!(s.accept(10), Sn::Ignore, "below ExpCmdSN");
        assert_eq!(s.accept(14), Sn::Take);
        assert_eq!(s.accept(13 + 8), Sn::Ignore, "beyond the window");
        assert_eq!(s.max(), 13 + 8 - 1);
    }

    fn counting_fence() -> (Arc<Fence>, Arc<AtomicU32>) {
        let sent = Arc::new(AtomicU32::new(0));
        let s = sent.clone();
        let fence = Fence::new(move || {
            s.fetch_add(1, Ordering::SeqCst);
        });
        (fence, sent)
    }

    #[test]
    fn abort_below_waits_for_the_commands_on_their_way_and_aborts_them() {
        let s = Seq::new(u32::MAX - 1, 16, true);
        assert_eq!(s.accept(1), Sn::Take); // u32::MAX - 1, u32::MAX and 0 are on their way
        let (fence, sent) = counting_fence();
        s.abort_below(2, &fence);
        assert!(fence.waits());
        fence.release(); // the function has been applied
        assert_eq!(s.accept(0), Sn::Aborted);
        assert_eq!(s.accept(u32::MAX - 1), Sn::Aborted);
        assert_eq!(sent.load(Ordering::SeqCst), 0, "u32::MAX is still on its way");
        assert_eq!(s.accept(3), Sn::Take, "sent after the task management");
        assert_eq!(s.accept(u32::MAX), Sn::Aborted);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert_eq!(s.exp(), 2);
        assert_eq!(s.accept(2), Sn::Take);
        assert_eq!(s.exp(), 4);
        // Nothing missing: nothing to wait for.
        let (fence, _) = counting_fence();
        s.abort_below(4, &fence);
        assert!(!fence.waits());
        // An ended session forgets what waits.
        let (fence, sent) = counting_fence();
        s.abort_below(6, &fence);
        fence.release();
        s.cancel_aborts();
        assert_eq!(Arc::strong_count(&fence), 1);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        // With one connection there are no gaps to wait for.
        let one = Seq::new(5, 16, false);
        one.abort_below(9, &fence);
        assert_eq!(Arc::strong_count(&fence), 1);
    }

    #[test]
    fn a_fence_answers_once_every_aborted_command_has_finished() {
        let (fence, sent) = counting_fence();
        let (mut a, mut b) = (Tasks::default(), Tasks::default());
        a.running.insert(1, false);
        a.running.insert(2, false);
        b.running.insert(7, false);
        b.waiting.insert(9);
        a.abort_all(&fence);
        assert!(b.abort_all(&fence), "the waiting write is doomed");
        assert_eq!(b.doomed.iter().copied().collect::<Vec<_>>(), vec![9]);
        assert!(fence.waits());
        fence.release();
        let finish = |t: &mut Tasks, itt| {
            let (aborted, ready) = t.finished(itt);
            assert!(aborted);
            ready.iter().for_each(|f| f.release());
        };
        finish(&mut a, 2);
        finish(&mut b, 7);
        assert_eq!(sent.load(Ordering::SeqCst), 0, "command 1 still runs");
        finish(&mut a, 1);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // A fence with nothing to wait for answers when released.
        let (fence, sent) = counting_fence();
        assert!(!Tasks::default().abort([3], &fence));
        assert!(!fence.waits());
        fence.release();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
