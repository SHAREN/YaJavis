//! Мгновенные команды во время разговора: «стоп», «хватит», «пауза», «громче», «тише». Их слышит
//! штатный распознаватель команд Станции (программа spotcmd рядом с ядром) прямо на колонке,
//! без интернета и без расшифровки. Запущен он только пока Джарвис занят: в остальное время
//! процессор не тратится.

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};

/// Classic commands and Native commands must never cross session boundaries.
/// The weak pointer identifies a single native turn without retaining its audio resources.
#[derive(Clone)]
pub(crate) enum Scope {
    Classic,
    Native(Weak<crate::native_lab::Turn>),
}
impl Scope {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Classic, Self::Classic) => true,
            (Self::Native(a), Self::Native(b)) => Weak::ptr_eq(a,b),
            _ => false,
        }
    }
    fn native(&self) -> bool { matches!(self, Self::Native(_)) }
}
pub type OnHit = Arc<dyn Fn(String, Scope) + Send + Sync>;

/// Exact labels from the stock command model's words.txt; never match a substring.
pub(crate) fn stock_stop_phrase(phrase: &str) -> bool {
    matches!(phrase.trim().to_lowercase().as_str(), "стоп" | "хватит")
}

#[derive(Default)]
struct St {
    child: Option<u32>,
    scope: Option<Scope>,
    feed: Option<SyncSender<Vec<i16>>>,
    last_on: Option<Instant>,
    broken: Option<Instant>, // последний неудачный запуск: не перезапускать чаще раза в минуту
}

const IDLE_STOP: Duration = Duration::from_secs(120);

pub struct CmdSpotter {
    path: PathBuf,
    on_hit: OnHit,
    st: Arc<Mutex<St>>,
    active: Arc<AtomicBool>,
}

impl Drop for CmdSpotter {
    fn drop(&mut self) {
        if let Ok(mut st) = self.st.lock() {
            st.child = None;
            st.feed = None;
            self.active.store(false, Ordering::Release);
        }
    }
}

impl CmdSpotter {
    pub fn suspend(&self) {
        let mut st = self.st.lock().unwrap();
        st.feed = None;
        self.active.store(false, Ordering::Release);
    }

    /// End only this turn. A late cleanup must not suspend the next turn.
    pub(crate) fn suspend_native(&self, turn: &crate::native_lab::Turn) {
        let mut st = self.st.lock().unwrap();
        if let Some(Scope::Native(owner)) = &st.scope
            && std::ptr::eq(owner.as_ptr(), turn as *const _) {
            st.feed = None;
            self.active.store(false, Ordering::Release);
        }
    }

    /// None — программы spotcmd рядом нет (не та колонка или старая установка).
    pub fn new(data: &Path, on_hit: OnHit) -> Option<CmdSpotter> {
        let path = data.join("spotcmd");
        path.exists().then(|| CmdSpotter { path, on_hit, st: Arc::default(), active: Arc::new(AtomicBool::new(false)) })
    }

    /// Кадр микрофона, пока Джарвис занят. Запускает распознаватель, если он ещё не работает.
    pub fn feed(&self, pcm: &[i16]) {
        self.feed_scoped(pcm, Scope::Classic);
    }

    pub(crate) fn feed_native(&self, pcm: &[i16], turn: &Arc<crate::native_lab::Turn>) {
        if !turn.cancelled() {
            self.feed_scoped(pcm, Scope::Native(Arc::downgrade(turn)));
        }
    }

    fn feed_scoped(&self, pcm: &[i16], scope: Scope) {
        let mut st = self.st.lock().unwrap();
        st.last_on = Some(Instant::now());
        if st.child.is_some() && !st.scope.as_ref().is_some_and(|s| s.same(&scope)) {
            // Drop old input and wait for its child to be reaped. Never run two models.
            st.feed = None;
            self.active.store(false, Ordering::Release);
            return;
        }
        if st.child.is_none() && st.broken.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
            self.start(&mut st, scope);
        }
        if let Some(f) = &st.feed
            && let Err(TrySendError::Disconnected(_)) = f.try_send(pcm.to_vec())
        {
            st.feed = None; // не успевает — кадр пропускаем, Джарвис не ждёт
        }
    }

    /// Джарвис свободен: через 120 с распознаватель выключается (закрытый вход — он завершится сам).
    pub fn idle(&self) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let mut st = self.st.lock().unwrap();
        if st.child.is_some() && st.last_on.is_some_and(|t| t.elapsed() > IDLE_STOP) {
            st.child = None;
            st.feed = None;
            self.active.store(false, Ordering::Release);
        }
    }

    fn start(&self, st: &mut St, scope: Scope) {
        let mut cmd = Command::new(&self.path);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            let parent_pid = std::process::id() as libc::pid_t;
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if scope.native() { log::warn!(target:"jarvis::native_status","native_stop_detector spawn_failed"); }
                log::info!("команды: распознаватель не запустился: {e}");
                st.broken = Some(Instant::now());
                return;
            }
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            st.broken = Some(Instant::now());
            return;
        };
        let (tx, rx) = sync_channel::<Vec<i16>>(64);
        let pid = child.id();
        st.child = Some(pid);
        st.scope = Some(scope.clone());
        st.feed = Some(tx);
        if scope.native() { log::info!(target:"jarvis::native_status","native_stop_detector spawned"); }
        self.active.store(true, Ordering::Release);
        let started = Instant::now();
        let writer_active = self.active.clone();
        let _ = std::thread::Builder::new().name("spotcmd-in".into()).stack_size(128 * 1024).spawn(move || {
            let mut stdin: ChildStdin = stdin;
            for pcm in rx {
                if !writer_active.load(Ordering::Acquire) { break; }
                let mut buf = Vec::with_capacity(pcm.len() * 2);
                for v in pcm {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                if stdin.write_all(&buf).is_err() {
                    break;
                }
            }
        });
        let (on_hit, shared, active) = (self.on_hit.clone(), self.st.clone(), self.active.clone());
        let _ = std::thread::Builder::new().name("spotcmd-out".into()).stack_size(128 * 1024).spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let current = active.load(Ordering::Acquire) && shared.lock().unwrap().child == Some(pid);
                if current && let Some(p) = line.strip_prefix("HIT ") {
                    on_hit(p.trim().to_string(), scope.clone());
                }
            }
            let status = child.wait();
            let mut st = shared.lock().unwrap();
            if st.child == Some(pid) {
                let failed = st.feed.is_some() && started.elapsed() < Duration::from_secs(5);
                st.child = None;
                st.scope = None;
                st.feed = None;
                active.store(false, Ordering::Release);
                if scope.native() { log::info!(target:"jarvis::native_status","native_stop_detector exited early={failed}"); }
                if failed {
                    log::info!("команды: распознаватель сразу завершился ({status:?}) — попробую через минуту");
                    st.broken = Some(Instant::now());
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stock_stop_exact_labels_only() {
        for p in ["стоп", "СТОП", " хватит "] { assert!(super::stock_stop_phrase(p)); }
        for p in ["пауза", "громче", "тише", "стопка", "не стоп", "играй", ""] {
            assert!(!super::stock_stop_phrase(p));
        }
    }
}
