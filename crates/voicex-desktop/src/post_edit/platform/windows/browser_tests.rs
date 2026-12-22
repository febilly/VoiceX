//! Real, isolated Chromium renderer/UIA integration. The user profile and
//! page are temporary, and the test never reads an unrelated focused control.
use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use voicex_core::post_edit::range::{RangeError, RangeTracker, Snapshot};

struct Browser(Child);
impl Drop for Browser {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // This PID belongs only to the test's disposable profile.
            let _ = Command::new("taskkill")
                .args(["/PID", &self.0.id().to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn browser_path() -> PathBuf {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CHROME_PATH") {
        candidates.push(PathBuf::from(path));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            let base = PathBuf::from(base);
            candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .expect("Chromium or Edge is required for the real UIA integration test")
}

const FIXTURE: &str = r#"<!doctype html>
<meta charset="utf-8"><title>VoiceX UIA fixture</title>
<style>body { font: 24px sans-serif; } input, [contenteditable] { display: block;
width: 500px; min-height: 50px; border: 1px solid black; margin: 20px; }</style>
<label for="plain">Plain input</label><input id="plain" value="">
<label for="textarea">Text area</label><textarea id="textarea"></textarea>
<div id="rich" role="textbox" aria-multiline="true" contenteditable="true"></div>
<script>
function selectEnd(id) {
  const e = document.getElementById(id);
  e.focus();
  if (typeof e.value === 'string') {
    e.setSelectionRange(e.value.length, e.value.length);
  } else {
    const range = document.createRange();
    range.selectNodeContents(e);
    range.collapse(false);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }
}
function seed(id, value) {
  const e = document.getElementById(id);
  if (typeof e.value === 'string') e.value = value;
  else if (!value) e.replaceChildren(document.createElement('br'));
  else e.textContent = value;
  selectEnd(id);
}
function rerender(value) {
  const e = document.getElementById('rich');
  // Framework-style replacement of the text nodes, NOT the editor itself.
  const span = document.createElement('span');
  span.textContent = value;
  e.replaceChildren(span);
  selectEnd('rich');
}
</script>"#;

type Cdp = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn cdp_call(socket: &mut Cdp, id: u64, method: &str, params: Value) -> Value {
    socket
        .send(Message::Text(
            json!({"id": id, "method": method, "params": params})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = socket.next().await.unwrap().unwrap();
            let Ok(message) = response.to_text() else {
                continue;
            };
            let event: Value = serde_json::from_str(message).unwrap();
            if event["id"].as_u64() == Some(id) {
                assert!(event.get("error").is_none(), "CDP {method}: {event}");
                return event["result"].clone();
            }
        }
    })
    .await
    .expect("CDP response timeout")
}

async fn evaluate(socket: &mut Cdp, id: u64, expression: &str) {
    let response = cdp_call(
        socket,
        id,
        "Runtime.evaluate",
        json!({"expression": expression, "returnByValue": true}),
    )
    .await;
    assert!(
        response.get("exceptionDetails").is_none(),
        "fixture script: {response}"
    );
}

// The CDP target advertises its navigation URL before the renderer has
// finished loading the document and executing the fixture's script.
async fn wait_fixture_ready(socket: &mut Cdp) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let response = cdp_call(
            socket,
            2,
            "Runtime.evaluate",
            json!({
                "expression": "({url: location.href, title: document.title, ready: document.readyState === 'complete' && typeof seed === 'function' && typeof rerender === 'function' && !!document.getElementById('rich')})",
                "returnByValue": true
            }),
        )
        .await;
        let state = &response["result"]["value"];
        if state["ready"] == true {
            assert_eq!(state["title"], "VoiceX UIA fixture");
            return;
        }
        assert!(Instant::now() < deadline, "fixture not ready: {response}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn connect(profile: &Path, browser: &mut Browser) -> Cdp {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        assert!(
            browser.0.try_wait().unwrap().is_none(),
            "fixture browser exited before providing a page"
        );
        if let Ok(port_file) = std::fs::read_to_string(profile.join("DevToolsActivePort"))
            && let Some(port) = port_file.lines().next()
            && let Ok(port) = port.parse::<u16>()
            && let Ok(response) = client
                .get(format!("http://127.0.0.1:{port}/json/list"))
                .send()
                .await
            && let Ok(pages) = response.json::<Vec<Value>>().await
            && let Some(url) = pages.iter().find_map(|page| {
                (page["type"] == "page"
                    && page["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with("fixture.html")))
                .then(|| page["webSocketDebuggerUrl"].as_str())
                .flatten()
            })
        {
            return tokio_tungstenite::connect_async(url).await.unwrap().0;
        }
        assert!(Instant::now() < deadline, "fixture CDP page not available");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// These probes run only in the isolated fixture, before the production
// regression assertions. Inspect all editor states even when one of the
// native reader's assertions would stop the test at its first failure.
fn describe_fixture_ranges(element: &IUIAutomationElement, reader: &NativeReader) {
    let Ok(pattern) =
        (unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) })
    else {
        println!("fixture does not expose TextPattern");
        return;
    };
    println!(
        "fixture name: {:?}, control: {:?}, value: {:?}",
        unsafe { element.CurrentName() }.map(|name| name.to_string()),
        unsafe { element.CurrentControlType() },
        read_value_pattern(element)
    );
    let Ok(document) = (unsafe { pattern.DocumentRange() }) else {
        println!("fixture DocumentRange unavailable");
        return;
    };
    let read = |range: &IUIAutomationTextRange| {
        unsafe { range.GetText(128) }.map(|value| value.to_string())
    };
    println!(
        "fixture document: {:?}, collapse comparison: {:?}",
        read(&document),
        unsafe {
            document.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &document,
                TextPatternRangeEndpoint_End,
            )
        }
    );
    let local = match local_window(element, CONTEXT_UNITS) {
        Ok((window, clipped)) => {
            println!(
                "fixture local window: {:?}, clipped: {clipped:?}",
                read(&window)
            );
            Some(window)
        }
        Err(error) => {
            println!("fixture local window unavailable: {error:?}");
            None
        }
    };
    println!(
        "fixture selection count: {:?}",
        unsafe { pattern.GetSelection() }.and_then(|ranges| unsafe { ranges.Length() })
    );
    let selection = selected_range(element, &pattern);
    let caret_pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) };
    let caret = caret_pattern.and_then(|pattern| {
        let mut active = Default::default();
        let range = unsafe { pattern.GetCaretRange(&mut active) }?;
        println!("fixture active caret: {}", active.as_bool());
        Ok(range)
    });
    // A selection range can differ from the independently reported active caret.
    let candidates = [("selection", selection.ok()), ("caret", caret.ok())];
    for (source, range) in candidates {
        let Some(range) = range else {
            println!("fixture {source} unavailable");
            continue;
        };
        println!(
            "fixture {source} range in editor: {:?}",
            range_in_editor(reader.automation.as_ref().unwrap(), element, &range)
        );
        println!(
            "fixture {source} text: {:?}, collapse comparison: {:?}",
            read(&range),
            unsafe {
                range.CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &range,
                    TextPatternRangeEndpoint_End,
                )
            }
        );
        for (label, bounds) in [
            ("document", Some(&document)),
            ("local", local.as_ref()),
            ("retained", reader.window.as_ref()),
        ] {
            let Some(bounds) = bounds else {
                continue;
            };
            for (name, endpoint) in [
                ("start", TextPatternRangeEndpoint_Start),
                ("end", TextPatternRangeEndpoint_End),
            ] {
                let to_start = unsafe {
                    range.CompareEndpoints(endpoint, bounds, TextPatternRangeEndpoint_Start)
                };
                let to_end = unsafe {
                    range.CompareEndpoints(endpoint, bounds, TextPatternRangeEndpoint_End)
                };
                let prefix = unsafe { bounds.Clone() }.and_then(|prefix| {
                    unsafe {
                        prefix.MoveEndpointByRange(TextPatternRangeEndpoint_End, &range, endpoint)
                    }?;
                    read(&prefix)
                });
                let suffix = unsafe { bounds.Clone() }.and_then(|suffix| {
                    unsafe {
                        suffix.MoveEndpointByRange(TextPatternRangeEndpoint_Start, &range, endpoint)
                    }?;
                    read(&suffix)
                });
                println!(
                    "fixture {label} {source} {name}: start={to_start:?}, end={to_end:?}, prefix={prefix:?}, suffix={suffix:?}"
                );
            }
        }
    }
}

async fn probe_fixture(reader: &NativeReader, pid: u32, stage: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let automation = reader.automation.as_ref().unwrap();
    loop {
        if let Ok(focus) = unsafe { automation.GetFocusedElement() }
            && unsafe { focus.CurrentProcessId() }.ok() == Some(pid as i32)
        {
            let resolved = resolve_editable_focus(automation, focus, pid);
            if let Ok(element) = resolved {
                let text_matches = |text: &str| {
                    text.trim_matches(voicex_core::post_edit::range::is_blank) == expected
                };
                let value = read_value_pattern(&element).is_ok_and(|value| text_matches(&value));
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                };
                let document = pattern
                    .and_then(|pattern| unsafe { pattern.DocumentRange() })
                    .and_then(|range| unsafe { range.GetText(128) })
                    .is_ok_and(|text| text_matches(&text.to_string()));
                if value || document || Instant::now() >= deadline {
                    println!("fixture probe {stage}: expected={expected:?}");
                    describe_fixture_ranges(&element, reader);
                    return;
                }
            }
        }
        if Instant::now() >= deadline {
            println!("fixture probe {stage}: focused editable target unavailable");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn sample(
    reader: &mut NativeReader,
    pid: u32,
    capture: bool,
    expected: &str,
) -> OwnedSnapshot {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let result = if capture {
            reader.capture(0, pid, CONTEXT_UNITS)
        } else {
            reader.read(0)
        };
        match result {
            Ok(snapshot)
                if snapshot
                    .text
                    .trim_matches(voicex_core::post_edit::range::is_blank)
                    == expected =>
            {
                println!(
                    "fixture read {:?}, caret {:?}, composition {:?}",
                    snapshot.text, snapshot.selection_utf16, snapshot.composition
                );
                return snapshot;
            }
            Ok(snapshot) if Instant::now() >= deadline => {
                panic!(
                    "fixture text did not settle: expected {expected:?}, got {:?}, caret {:?}",
                    snapshot.text, snapshot.selection_utf16
                );
            }
            Err(error) if Instant::now() >= deadline => {
                let focus = reader
                    .automation
                    .as_ref()
                    .ok()
                    .and_then(|automation| unsafe { automation.GetFocusedElement() }.ok());
                if let Some(focus) = focus {
                    println!(
                        "focused metadata: pid={:?}, control={:?}, expected PID={pid}",
                        unsafe { focus.CurrentProcessId() },
                        unsafe { focus.CurrentControlType() }
                    );
                    if unsafe { focus.CurrentProcessId() }.ok() == Some(pid as i32)
                        && check_control(reader.automation.as_ref().unwrap(), &focus).is_ok()
                    {
                        describe_fixture_ranges(&focus, reader);
                    }
                }
                panic!(
                    "fixture UIA read failed: {error:?}; capture={capture}; expected={expected:?}"
                );
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

fn snapshot(value: &OwnedSnapshot) -> Snapshot<'_> {
    Snapshot {
        target: value.target,
        text: &value.text,
        selection_utf16: value.selection_utf16.clone(),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "real Chromium GUI; explicitly run by Windows CI with an isolated profile"]
async fn chromium_editor_retains_verified_injection_across_dom_rerender() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().join("fixture.html");
    std::fs::write(&fixture, FIXTURE).unwrap();
    let profile = temp.path().join("profile");
    let exe = browser_path();
    let url = reqwest::Url::from_file_path(&fixture).expect("absolute fixture file URL");
    let mut browser = Browser(
        Command::new(&exe)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("--app={url}"))
            .args([
                "--remote-debugging-port=0",
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-sync",
                "--disable-component-update",
                "--disable-extensions",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = browser.0.id();
    let mut socket = connect(&profile, &mut browser).await;
    cdp_call(&mut socket, 1, "Page.bringToFront", json!({})).await;
    wait_fixture_ready(&mut socket).await;
    // The native reader checks this browser's actual focused element and PID.
    // All text below is a synthetic fixture, never user text.
    let mut reader = NativeReader::new();
    // Probe native range APIs independently of the correction algorithm. This
    // first pass gathers evidence for all four editors and all edit phases.
    for (id, key, prefix) in [
        (100, "plain", "前文："),
        (110, "textarea", "前文："),
        (120, "rich", "前文："),
        (130, "rich", ""),
    ] {
        evaluate(&mut socket, id, &format!("seed('{key}', '{prefix}')")).await;
        probe_fixture(&reader, pid, &format!("{key} {prefix:?} before"), prefix).await;
        cdp_call(
            &mut socket,
            id + 1,
            "Input.insertText",
            json!({"text": "支座返力"}),
        )
        .await;
        probe_fixture(
            &reader,
            pid,
            &format!("{key} {prefix:?} inserted"),
            &format!("{prefix}支座返力"),
        )
        .await;
        let correction = if key == "rich" {
            format!("rerender('{prefix}支座反力')")
        } else {
            format!("seed('{key}', '{prefix}支座反力')")
        };
        evaluate(&mut socket, id + 2, &correction).await;
        probe_fixture(
            &reader,
            pid,
            &format!("{key} {prefix:?} corrected"),
            &format!("{prefix}支座反力"),
        )
        .await;
        let continuation = if key == "rich" {
            format!("rerender('{prefix}支座反力继续写')")
        } else {
            format!("seed('{key}', '{prefix}支座反力继续写')")
        };
        evaluate(&mut socket, id + 3, &continuation).await;
        probe_fixture(
            &reader,
            pid,
            &format!("{key} {prefix:?} continuation"),
            &format!("{prefix}支座反力继续写"),
        )
        .await;
    }
    for (id, key, prefix) in [
        (10, "plain", "前文："),
        (20, "textarea", "前文："),
        (30, "rich", "前文："),
        (40, "rich", ""),
    ] {
        evaluate(&mut socket, id, &format!("seed('{key}', '{prefix}')")).await;
        let before = sample(&mut reader, pid, true, prefix).await;
        let caret = before.selection_utf16.as_ref().expect("fixture caret");
        assert_eq!(caret.start, caret.end, "fixture caret must be collapsed");
        if !prefix.is_empty() {
            assert_eq!(caret.end, prefix.encode_utf16().count());
        }
        cdp_call(
            &mut socket,
            id + 1,
            "Input.insertText",
            json!({"text": "支座返力"}),
        )
        .await;
        let after = sample(&mut reader, pid, false, &format!("{prefix}支座返力")).await;
        let tracker =
            RangeTracker::from_before_after(&snapshot(&before), &snapshot(&after), "支座返力")
                .unwrap_or_else(|error| {
                    panic!(
                        "{key} baseline: {error:?}, before={:?}, after={:?}",
                        before.text, after.text
                    )
                });
        let correction = if key == "rich" {
            format!("rerender('{prefix}支座反力')")
        } else {
            format!("seed('{key}', '{prefix}支座反力')")
        };
        evaluate(&mut socket, id + 2, &correction).await;
        let edited = sample(&mut reader, pid, false, &format!("{prefix}支座反力")).await;
        assert_eq!(tracker.slice(&snapshot(&edited)), Ok("支座反力"));
        let continuation = if key == "rich" {
            format!("rerender('{prefix}支座反力继续写')")
        } else {
            format!("seed('{key}', '{prefix}支座反力继续写')")
        };
        evaluate(&mut socket, id + 3, &continuation).await;
        let continued = sample(&mut reader, pid, false, &format!("{prefix}支座反力继续写")).await;
        assert_eq!(
            tracker.slice(&snapshot(&continued)),
            Err(RangeError::Ambiguous)
        );
        println!("real Chromium {key}: baseline, correction and continuation guard passed");
        reader.clear();
    }
}
