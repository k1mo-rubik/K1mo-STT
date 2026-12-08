use super::*;
use std::{env, fs, path::PathBuf, process::Command};

struct TestBrowser {
    child: std::process::Child,
    window: Option<HWND>,
}

impl Drop for TestBrowser {
    fn drop(&mut self) {
        // Only the child with our newly created private profile.
        if let Some(window) = self.window {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(window, &mut pid) };
            if pid == self.child.id() {
                unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
                let end = Instant::now() + Duration::from_secs(2);
                while self.child.try_wait().ok().flatten().is_none() && Instant::now() < end {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn title(window: HWND) -> String {
    let mut text = [0; 220];
    let len = unsafe { GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32) };
    String::from_utf16_lossy(&text[..len as usize])
}

#[test]
#[ignore = "Opens its own temporary local Chromium window on the interactive Windows desktop"]
fn chromium_inserts_complete_long_dictation_at_selection() {
    let directory = tempfile::tempdir().unwrap();
    let marker = format!("k1mo-local-editor-{}", std::process::id());
    let text: String = (0..160)
        .map(|i| format!("Абзац {i} — Chromium, Rust 🦀 и café.\n"))
        .collect();
    let page = r#"<!doctype html><meta charset=utf-8>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; form-action 'none'">
<title>__MARKER__ loading</title>
<div id="edit" contenteditable="plaintext-only" autofocus>before SELECT after</div>
<script>
const marker = '__MARKER__', payload = __PAYLOAD__, want = 'before ' + payload + ' after';
function select() {
  edit.focus();
  const range = document.createRange();
  range.setStart(edit.firstChild, 7);
  range.setEnd(edit.firstChild, 13);
  const selection = getSelection();
  selection.removeAllRanges();
  selection.addRange(range);
  if (document.hasFocus() && document.activeElement === edit) {
    document.title = marker + ' ready';
  } else { setTimeout(select, 50); }
}
addEventListener('load', () => requestAnimationFrame(() => requestAnimationFrame(select)));
let timer, pastes = 0;
edit.addEventListener('paste', e => {
  ++pastes;
  document.title = marker + ' paste bytes ' + e.clipboardData.getData('text/plain').length;
});
edit.addEventListener('input', () => {
  clearTimeout(timer);
  timer = setTimeout(() => {
    const text = edit.innerText.replaceAll('\r\n','\n');
    document.title = marker + (text === want && pastes === 1 ? ' exact' : ' length ' + text.length + '/' + want.length + ' pastes ' + pastes);
  }, 100);
});
</script>"#
        .replace("__MARKER__", &marker)
        .replace("__PAYLOAD__", &serde_json::to_string(&text).unwrap());
    let fixture = directory.path().join("field.html");
    fs::write(&fixture, page).unwrap();
    let chrome = [
        ("PROGRAMFILES", "Google/Chrome/Application/chrome.exe"),
        ("PROGRAMFILES(X86)", "Microsoft/Edge/Application/msedge.exe"),
    ]
    .into_iter()
    .filter_map(|(key, name)| env::var_os(key).map(|dir| PathBuf::from(dir).join(name)))
    .find(|path| path.is_file())
    .expect("Chrome or Edge is required");
    let child = Command::new(chrome)
        .arg(format!(
            "--user-data-dir={}",
            directory.path().join("profile").display()
        ))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-sync",
            "--disable-background-networking",
            "--disable-extensions",
            "--disable-component-update",
            "--proxy-server=http://127.0.0.1:9",
            "--host-resolver-rules=MAP * ~NOTFOUND",
            "--disable-session-crashed-bubble",
        ])
        .arg(format!(
            "--app=file:///{}",
            fixture.display().to_string().replace('\\', "/")
        ))
        .spawn()
        .unwrap();
    let mut browser = TestBrowser {
        child,
        window: None,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let target = loop {
        let target = Target::current();
        if target.process == browser.child.id()
            && target.focus != 0
            && title(target.foreground as HWND).starts_with(&format!("{marker} ready"))
        {
            browser.window = Some(target.foreground as HWND);
            break target;
        }
        assert!(
            Instant::now() < deadline,
            "Private editor did not acquire foreground; no input sent"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let before = clipboard_paste::fingerprint_for_test().unwrap();
    let pending = PendingInsertion::new(target, &text);
    loop {
        if let Some(result) = pending.poll() {
            result.unwrap();
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(15));
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = title(target.foreground as HWND);
        if status.starts_with(&format!("{marker} exact")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "DOM verification failed: {status}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let after = clipboard_paste::fingerprint_for_test().unwrap();
    assert!(
        before == after,
        "Clipboard formats or contents changed during the test"
    );
}
