//! process_watch — **子孫プロセスを数え、自分の子でないプロセスの終了を見張る**小さな部品（OS ごと）。
//!
//! 使い手は agent_panel の idle（使っていないエージェントを止める弁）。バックグラウンドのジョブを
//! 待っているエージェントを止める前に、エージェントの子孫からジョブのシェルを探し（[`descendants`]）、
//! 見張りを開いて（[`ProcessWatch::open`]）からエージェント本体だけを止める。ジョブのシェルは
//! necoder の子ではない（エージェントの子）ので、`Child::wait` では待てない:
//!
//! | OS | 見張り方 |
//! |---|---|
//! | Windows | `OpenProcess(SYNCHRONIZE)` の handle を `WaitForSingleObject` で待つ |
//! | Linux | `pidfd_open` の fd を `poll` で待つ |
//! | macOS | `kqueue` の `EVFILT_PROC` / `NOTE_EXIT` を待つ |
//!
//! どれも**開いた時点のプロセスそのもの**を指す（PID が再利用されても別のプロセスを待たない）。
//! 開く前に PID が再利用される隙は残るので、開いた後にコマンドラインを読み直して確かめる
//! （[`ProcessWatch::command_line`]）。Unix では自分の子でないプロセスの終了コードは取れない
//! （終わったことだけ分かる）。

use std::io;
use std::time::Duration;

/// プロセス 1 つ（一覧の 1 行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    /// 親の PID（親が先に終わっていれば、もう居ないプロセスの番号のことがある）。
    pub parent: u32,
    /// コマンドライン（読めなければ `None`）。
    pub command_line: Option<String>,
}

/// `root` の子孫（`root` 自身は含まない・近い順）。コマンドラインも読む。
pub fn descendants(root: u32) -> io::Result<Vec<ProcessEntry>> {
    let table = imp::snapshot()?;
    let parents: Vec<(u32, u32)> = table
        .iter()
        .map(|entry| (entry.pid, entry.parent))
        .collect();
    let wanted = descendant_pids(&parents, root);
    Ok(table
        .into_iter()
        .filter(|entry| wanted.contains(&entry.pid))
        .map(|mut entry| {
            if entry.command_line.is_none() {
                entry.command_line = imp::command_line(entry.pid);
            }
            entry
        })
        .collect())
}

/// `(pid, 親の pid)` の表から `root` の子孫を集める（`root` 自身は含まない）。輪になっていても止まる。
pub fn descendant_pids(table: &[(u32, u32)], root: u32) -> Vec<u32> {
    let mut found: Vec<u32> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, entry_parent) in table {
            if entry_parent == parent && pid != root && pid != parent && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

/// 1 つのプロセスの終了の見張り。開いた時点のプロセスそのものを指す（drop で閉じる）。
pub struct ProcessWatch {
    pid: u32,
    inner: imp::Watch,
}

impl ProcessWatch {
    /// 見張りを開く。プロセスが無い（もう終わった）・開く権限が無い時はエラー。
    pub fn open(pid: u32) -> io::Result<ProcessWatch> {
        Ok(ProcessWatch {
            pid,
            inner: imp::Watch::open(pid)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 見張っているプロセスのコマンドライン（開く前に PID が再利用されていないかの確かめに使う）。
    pub fn command_line(&self) -> Option<String> {
        self.inner.command_line(self.pid)
    }

    /// 終わるまで最長 `timeout` 待つ。終わったら `true`、まだ動いていれば `false`。
    pub fn wait(&self, timeout: Duration) -> io::Result<bool> {
        self.inner.wait(timeout)
    }
}

#[cfg(windows)]
mod imp {
    use super::ProcessEntry;
    use std::io;
    use std::time::Duration;
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, UNICODE_STRING, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    /// 閉じ忘れない handle。
    struct OwnedHandle(HANDLE);

    // SAFETY: プロセスの handle はカーネルの物で、どのスレッドから待っても閉じても良い（見張りは
    // 別スレッドで待つ）。中身を共有して書き換える物は無い。
    unsafe impl Send for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: 自分で開いた有効な handle を 1 度だけ閉じる。
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn snapshot() -> io::Result<Vec<ProcessEntry>> {
        // SAFETY: 引数は定数と 0（全プロセス）。返り値は下で確かめる。
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut entries = Vec::new();
        // SAFETY: `entry` は dwSize を設定した PROCESSENTRY32W で、snapshot は有効な handle。
        let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while more {
            entries.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                command_line: None,
            });
            // SAFETY: 同上。
            more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        Ok(entries)
    }

    fn open(pid: u32, access: u32) -> io::Result<OwnedHandle> {
        // SAFETY: 権限と PID を渡すだけ。失敗は null で返る。
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle(handle))
    }

    pub(super) fn command_line(pid: u32) -> Option<String> {
        let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
        command_line_of(&handle)
    }

    /// `ProcessCommandLineInformation`（Windows 8.1 以降）: UNICODE_STRING の後ろに本文が続く。
    fn command_line_of(handle: &OwnedHandle) -> Option<String> {
        let mut needed: u32 = 0;
        // SAFETY: 長さ 0 で必要な大きさだけを聞く（失敗が返るのは想定どおり）。
        unsafe {
            NtQueryInformationProcess(
                handle.0,
                ProcessCommandLineInformation,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if (needed as usize) < std::mem::size_of::<UNICODE_STRING>() {
            return None;
        }
        // u64 で取って UNICODE_STRING の並びの要件を満たす。
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: buffer は needed バイト以上あり、関数はその中にだけ書く。
        let status = unsafe {
            NtQueryInformationProcess(
                handle.0,
                ProcessCommandLineInformation,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        if status < 0 {
            return None;
        }
        // SAFETY: 成功したので先頭は UNICODE_STRING で、Buffer は同じ buffer の中の Length バイトを指す。
        let text = unsafe {
            let header = &*(buffer.as_ptr() as *const UNICODE_STRING);
            if header.Buffer.is_null() {
                return None;
            }
            std::slice::from_raw_parts(header.Buffer, usize::from(header.Length) / 2)
        };
        Some(String::from_utf16_lossy(text))
    }

    pub(super) struct Watch(OwnedHandle);

    impl Watch {
        pub(super) fn open(pid: u32) -> io::Result<Watch> {
            open(pid, PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION).map(Watch)
        }

        pub(super) fn command_line(&self, _pid: u32) -> Option<String> {
            command_line_of(&self.0)
        }

        pub(super) fn wait(&self, timeout: Duration) -> io::Result<bool> {
            // INFINITE（u32::MAX）にならないよう 1 つ手前で頭打ちにする（約 49 日）。
            let millis = u32::try_from(timeout.as_millis())
                .unwrap_or(u32::MAX - 1)
                .min(u32::MAX - 1);
            // SAFETY: SYNCHRONIZE 付きで開いた有効な handle を待つだけ。
            match unsafe { WaitForSingleObject((self.0).0, millis) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::ProcessEntry;
    use std::io;

    /// `ps` の 1 回で PID・親・コマンドラインを読む（mac と Linux で同じ書式）。
    pub(super) fn snapshot() -> io::Result<Vec<ProcessEntry>> {
        let output = child_process::command("ps")
            .args(["-A", "-ww", "-o", "pid=", "-o", "ppid=", "-o", "args="])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("ps が失敗した"));
        }
        Ok(parse_ps(&String::from_utf8_lossy(&output.stdout)))
    }

    pub(super) fn parse_ps(text: &str) -> Vec<ProcessEntry> {
        text.lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse().ok()?;
                let parent = fields.next()?.parse().ok()?;
                let command_line = fields.collect::<Vec<_>>().join(" ");
                Some(ProcessEntry {
                    pid,
                    parent,
                    command_line: (!command_line.is_empty()).then_some(command_line),
                })
            })
            .collect()
    }

    pub(super) fn command_line(pid: u32) -> Option<String> {
        let output = child_process::command("ps")
            .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && !text.is_empty()).then_some(text)
    }

    fn pid_t(pid: u32) -> io::Result<libc::pid_t> {
        libc::pid_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) use linux::Watch;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux {
        use std::io;
        use std::time::Duration;

        /// `pidfd_open` の fd（drop で閉じる）。
        pub(crate) struct Watch(libc::c_int);

        impl Watch {
            pub(crate) fn open(pid: u32) -> io::Result<Watch> {
                let pid = super::pid_t(pid)?;
                // SAFETY: pidfd_open(pid, 0) は fd を返すだけ。失敗は -1。
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let fd = libc::c_int::try_from(fd)
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
                Ok(Watch(fd))
            }

            pub(crate) fn command_line(&self, pid: u32) -> Option<String> {
                super::command_line(pid)
            }

            pub(crate) fn wait(&self, timeout: Duration) -> io::Result<bool> {
                let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
                let mut poll = libc::pollfd {
                    fd: self.0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: 1 要素の pollfd を渡す。
                let ready = unsafe { libc::poll(&mut poll, 1, millis) };
                if ready < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(ready > 0)
            }
        }

        impl Drop for Watch {
            fn drop(&mut self) {
                // SAFETY: 自分で開いた fd を 1 度だけ閉じる。
                unsafe { libc::close(self.0) };
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) use macos::Watch;

    #[cfg(target_os = "macos")]
    mod macos {
        use std::io;
        use std::time::Duration;

        /// `EVFILT_PROC` / `NOTE_EXIT` を登録した kqueue（drop で閉じる）。
        pub(crate) struct Watch(libc::c_int);

        impl Watch {
            pub(crate) fn open(pid: u32) -> io::Result<Watch> {
                let pid = super::pid_t(pid)?;
                // SAFETY: 新しい kqueue を作るだけ。
                let queue = unsafe { libc::kqueue() };
                if queue < 0 {
                    return Err(io::Error::last_os_error());
                }
                let watch = Watch(queue);
                // SAFETY: zeroed の kevent は有効な値（全項目が整数かポインタ）。
                let mut change: libc::kevent = unsafe { std::mem::zeroed() };
                change.ident = pid as libc::uintptr_t;
                change.filter = libc::EVFILT_PROC;
                change.flags = libc::EV_ADD | libc::EV_ONESHOT;
                change.fflags = libc::NOTE_EXIT;
                // SAFETY: 1 件の変更を登録するだけ（受け取りは 0 件）。
                let result = unsafe {
                    libc::kevent(
                        watch.0,
                        &change,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if result < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(watch)
            }

            pub(crate) fn command_line(&self, pid: u32) -> Option<String> {
                super::command_line(pid)
            }

            pub(crate) fn wait(&self, timeout: Duration) -> io::Result<bool> {
                let timeout = libc::timespec {
                    tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
                    tv_nsec: libc::c_long::from(timeout.subsec_nanos() as i32),
                };
                // SAFETY: zeroed の kevent は有効な値。受け取りは 1 件まで。
                let mut event: libc::kevent = unsafe { std::mem::zeroed() };
                let ready =
                    unsafe { libc::kevent(self.0, std::ptr::null(), 0, &mut event, 1, &timeout) };
                if ready < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(ready > 0)
            }
        }

        impl Drop for Watch {
            fn drop(&mut self) {
                // SAFETY: 自分で作った kqueue を 1 度だけ閉じる。
                unsafe { libc::close(self.0) };
            }
        }
    }

    /// そのほかの Unix: `kill(pid, 0)` で 1 秒ごとに確かめる（PID の再利用には弱い）。
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    pub(super) struct Watch(libc::pid_t);

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    impl Watch {
        pub(super) fn open(pid: u32) -> io::Result<Watch> {
            let pid = pid_t(pid)?;
            let watch = Watch(pid);
            if watch.gone() {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(watch)
        }

        fn gone(&self) -> bool {
            // SAFETY: シグナル 0 は届くかどうかを確かめるだけ。
            unsafe { libc::kill(self.0, 0) != 0 }
            &&io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }

        pub(super) fn command_line(&self, pid: u32) -> Option<String> {
            command_line(pid)
        }

        pub(super) fn wait(&self, timeout: std::time::Duration) -> io::Result<bool> {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if self.gone() {
                    return Ok(true);
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                std::thread::sleep((deadline - now).min(std::time::Duration::from_secs(1)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descendants_are_collected_through_every_generation_even_in_a_loop() {
        let table = [
            (10, 1),
            (11, 10),
            (12, 11),
            (13, 10),
            (20, 2),
            (30, 31),
            (31, 30),
        ];
        let mut found = descendant_pids(&table, 10);
        found.sort();
        assert_eq!(found, vec![11, 12, 13], "孫まで・自分自身と他人は入れない");
        assert!(descendant_pids(&table, 12).is_empty());
        let mut looped = descendant_pids(&table, 30);
        looped.sort();
        assert_eq!(looped, vec![31], "輪になっていても止まる・自分は入れない");
    }

    #[cfg(unix)]
    #[test]
    fn ps_lines_become_entries() {
        let entries = imp::parse_ps(
            "  1     0 /sbin/launchd\n 42     1 bash -c sleep 30\nbad line\n 43 42\n",
        );
        assert_eq!(
            entries,
            vec![
                ProcessEntry {
                    pid: 1,
                    parent: 0,
                    command_line: Some("/sbin/launchd".into())
                },
                ProcessEntry {
                    pid: 42,
                    parent: 1,
                    command_line: Some("bash -c sleep 30".into())
                },
                ProcessEntry {
                    pid: 43,
                    parent: 42,
                    command_line: None
                },
            ]
        );
    }

    /// 自分の子を「子でないプロセス」に見立てて、一覧・コマンドライン・終了の見張りを通しで確かめる。
    #[test]
    fn a_child_is_listed_and_its_exit_is_seen() {
        #[cfg(windows)]
        let mut child = child_process::command("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul & rem process-watch-marker"])
            .spawn()
            .expect("cmd を起こせる");
        #[cfg(unix)]
        let mut child = child_process::command("sh")
            .args(["-c", "sleep 30; : process-watch-marker"])
            .spawn()
            .expect("sh を起こせる");

        let found = descendants(std::process::id()).expect("一覧を読める");
        let entry = found
            .iter()
            .find(|entry| entry.pid == child.id())
            .expect("子は子孫に入る");
        assert!(
            entry
                .command_line
                .as_deref()
                .is_some_and(|line| line.contains("process-watch-marker")),
            "コマンドラインを読める: {entry:?}"
        );

        let watch = ProcessWatch::open(child.id()).expect("見張りを開ける");
        assert!(
            watch
                .command_line()
                .is_some_and(|line| line.contains("process-watch-marker")),
            "開いた見張りからもコマンドラインを読める"
        );
        assert!(
            !watch.wait(Duration::from_millis(200)).expect("待てる"),
            "動いている間は false"
        );
        child.kill().expect("止められる");
        assert!(
            watch.wait(Duration::from_secs(10)).expect("待てる"),
            "終わったら true"
        );
        child.wait().expect("回収できる");
    }
}
