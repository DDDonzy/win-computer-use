use serde_json::{Value, json};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

struct McpHarness {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    rx: Receiver<Result<String, String>>,
    next_id: u64,
}

impl McpHarness {
    fn start() -> Self {
        let exe = env!("CARGO_BIN_EXE_win-computer-use");
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Failed to spawn win-computer-use.exe");

        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                        if !trimmed.is_empty() && tx.send(Ok(trimmed)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });

        let mut harness = Self {
            child,
            stdin,
            rx,
            next_id: 1,
        };
        harness.initialize();
        harness
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let s = serde_json::to_string(&msg).unwrap();
        self.stdin.write_all(s.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();

        let line = self
            .rx
            .recv_timeout(Duration::from_secs(60))
            .expect("Timed out waiting for MCP response")
            .expect("Stdout read failed");
        let resp: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("Invalid JSON from MCP stdout ({e}): {line:?}"));
        assert_eq!(resp["id"], id);
        resp
    }

    fn notify(&mut self, method: &str) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method
        });
        let s = serde_json::to_string(&msg).unwrap();
        self.stdin.write_all(s.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    fn initialize(&mut self) {
        let init = self.call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "win32_e2e_tests", "version": "1.0" }
            }),
        );
        assert!(init.get("result").is_some(), "initialize failed: {init:?}");
        self.notify("notifications/initialized");
    }

    fn computer_exec(&mut self, code: &str, timeout_ms: u64) -> Value {
        let resp = self.call(
            "tools/call",
            json!({
                "name": "computer_exec",
                "arguments": {
                    "code": code,
                    "timeout_ms": timeout_ms,
                    "return_image": false
                }
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "JSON-RPC error from computer_exec: {resp:?}"
        );
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }
}

impl Drop for McpHarness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Live E2E test against a deterministic WinForms GUI window launched on `WinSta0\Default`.
/// Run with: `cargo test --test win32_e2e_tests -- --ignored --nocapture`
#[test]
#[ignore = "Requires interactive WinSta0\\Default desktop access"]
fn safe_test_window_mcp_stdio_e2e() {
    let mut mcp = McpHarness::start();

    // Write a temporary deterministic WinForms script to %TEMP% so powershell.exe creates
    // a visible top-level window on WinSta0\Default with UIA controls + high-contrast panel.
    let ps_script_path = std::env::temp_dir().join("agy_safe_test_window.ps1");
    let ps_script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

Add-Type -ReferencedAssemblies System.Windows.Forms -TypeDefinition @"
using System.Windows.Forms;
public class AgyNoActivateForm : Form {
    public bool IsNoActivate { get { return true; } }
    protected override bool ShowWithoutActivation { get { return true; } }
    protected override CreateParams CreateParams {
        get {
            CreateParams cp = base.CreateParams;
            cp.ExStyle |= 0x08000000; // WS_EX_NOACTIVATE
            return cp;
        }
    }
}
"@

$form = New-Object AgyNoActivateForm
$form.Text = 'WCU_SAFE_TEST_WINDOW'
$form.Name = 'AgySafeTestForm'
$form.ClientSize = New-Object System.Drawing.Size(520, 340)
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(160, 140)
$form.FormBorderStyle = 'FixedSingle'
$form.BackColor = [System.Drawing.Color]::FromArgb(30, 32, 38)

$box = New-Object System.Windows.Forms.TextBox
$box.Name = 'InputBox'
$box.AccessibleName = 'InputBox'
$box.TabStop = $false
$box.Location = New-Object System.Drawing.Point(20, 20)
$box.Size = New-Object System.Drawing.Size(260, 28)
$box.Text = 'INITIAL'

$btn = New-Object System.Windows.Forms.Button
$btn.Name = 'ApplyBtn'
$btn.Text = 'Apply Change'
$btn.AccessibleName = 'Apply Change'
$btn.Location = New-Object System.Drawing.Point(295, 18)
$btn.Size = New-Object System.Drawing.Size(115, 32)
$btn.BackColor = [System.Drawing.Color]::FromArgb(225, 225, 230)

$closeBtn = New-Object System.Windows.Forms.Button
$closeBtn.Name = 'CloseBtn'
$closeBtn.Text = 'Close Window'
$closeBtn.AccessibleName = 'Close Window'
$closeBtn.Location = New-Object System.Drawing.Point(418, 18)
$closeBtn.Size = New-Object System.Drawing.Size(86, 32)
$closeBtn.BackColor = [System.Drawing.Color]::FromArgb(225, 225, 230)

$label = New-Object System.Windows.Forms.Label
$label.Name = 'StatusLabel'
$label.Text = 'STATE: BEFORE'
$label.ForeColor = [System.Drawing.Color]::White
$label.Location = New-Object System.Drawing.Point(20, 62)
$label.Size = New-Object System.Drawing.Size(480, 24)

$panel = New-Object System.Windows.Forms.Panel
$panel.Name = 'ColorPanel'
$panel.Location = New-Object System.Drawing.Point(20, 95)
$panel.Size = New-Object System.Drawing.Size(480, 220)
$panel.BackColor = [System.Drawing.Color]::FromArgb(40, 44, 52)

$btn.Add_Click({
    $label.Text = 'STATE: ' + $box.Text
    $panel.BackColor = [System.Drawing.Color]::FromArgb(30, 210, 95)
})

$closeBtn.Add_Click({
    $form.Close()
})

$form.Controls.AddRange(@($box, $btn, $closeBtn, $label, $panel))
$form.ActiveControl = $btn
[void]$form.ShowDialog()
"#;
    std::fs::write(&ps_script_path, ps_script).unwrap();

    let script_arg = ps_script_path.to_string_lossy().replace('\\', "\\\\");
    let e2e_code = format!(
        r#"
import time
launch = app_launch(
    "powershell.exe",
    args=["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-STA", "-File", "{script_arg}"],
    wait_window=True,
    title_hint="WCU_SAFE_TEST_WINDOW",
    timeout_ms=15000,
)
hwnd = launch["hwnd"]

# 1. Verify win_info inspects live window + occluded field, and rejects invalid HWND
info = win_info(hwnd)
bad_hwnd_err = ""
try:
    win_info("0x0")
except Exception as e:
    bad_hwnd_err = str(e)

# 2. Capture 1:1 baseline + export ROI preview via img_for_ai
before = win_capture(hwnd)
roi_w = before["width"] - 20 if before["width"] > 40 else before["width"]
roi_h = before["height"] - 20 if before["height"] > 40 else before["height"]
preview = img_for_ai(before["img_id"], region=[10, 10, roi_w, roi_h], max_dim=400, summary="safe test before")

# 3. Tier 1 UIA SetValue on the TextBox
set_res = ui_set_value(hwnd, "WCU_VERIFIED", automation_id="InputBox", expected_title="WCU_SAFE_TEST_WINDOW")

# 4. Find ApplyBtn via ui_tree and verify InputBox value, then click ApplyBtn in background (Tier 2) using view= coordinate inverse mapping
tree = ui_tree(hwnd, max_depth=8, max_nodes=100)
box_after_set = None
apply_node = None
for n in tree:
    if n.get("automation_id") == "InputBox":
        box_after_set = n.get("value")
    if n.get("automation_id") == "ApplyBtn" or n["name"] == "Apply Change":
        apply_node = n

if apply_node is None:
    raise RuntimeError("ApplyBtn not found in UIA tree")

# Compute center in preview coordinates relative to preview src_rect
cx_phys = apply_node["rect"]["x"] + apply_node["rect"]["w"] / 2.0 - info["rect"]["x"]
cy_phys = apply_node["rect"]["y"] + apply_node["rect"]["h"] / 2.0 - info["rect"]["y"]
px = (cx_phys - 10.0) * preview["scale_x"]
py = (cy_phys - 10.0) * preview["scale_y"]

click_res = win_click(
    hwnd,
    px,
    py,
    button="left",
    mode="background",
    view=preview["view_id"],
    expected_title="WCU_SAFE_TEST_WINDOW",
)
time.sleep(0.2)

# 5. Capture post-action image and verify img_diff on ROI directly
after = win_capture(hwnd)
diff = img_diff(before["img_id"], after["img_id"], region=[10, 10, roi_w, roi_h], threshold=15)

# Also inspect updated UIA StatusLabel
tree_after = ui_tree(hwnd, max_depth=8, max_nodes=100)
status_text = None
for n in tree_after:
    if n.get("automation_id") == "StatusLabel":
        status_text = n["name"]
        break

# 6. Close the test window cleanly via Tier 1 ui_invoke
close_res = ui_invoke(hwnd, automation_id="CloseBtn", expected_title="WCU_SAFE_TEST_WINDOW")
time.sleep(0.25)
closed_err = ""
try:
    win_info(hwnd)
except Exception as e:
    closed_err = str(e)

{{
    "launch_desktop": launch["desktop"],
    "hwnd": launch["hwnd_hex"],
    "info_has_occluded": "occluded" in info,
    "bad_hwnd_err": bad_hwnd_err,
    "set_tier": set_res["tier"],
    "click_tier": click_res["tier"],
    "click_takeover": click_res["takeover_used"],
    "changed_ratio": diff["changed_ratio"],
    "diff_bbox": diff["bbox"],
    "status_text": status_text,
    "box_after_set": box_after_set,
    "close_ok": close_res["ok"],
    "closed_err": closed_err,
    "preview_path": preview["path"],
}}
"#
    );

    let out = mcp.computer_exec(&e2e_code, 30_000);
    let _ = std::fs::remove_file(&ps_script_path);
    if let Some(preview_path) = out["result"]["preview_path"].as_str() {
        let _ = std::fs::remove_file(preview_path);
    }

    assert_eq!(out["ok"], true, "Safe window E2E failed: {out:#}");
    let res = &out["result"];
    println!("Safe Test Window E2E output: {res:#}");

    assert_eq!(res["launch_desktop"], "WinSta0\\Default");
    assert_eq!(res["info_has_occluded"], true);
    assert!(!res["bad_hwnd_err"].as_str().unwrap().is_empty());
    assert_eq!(res["set_tier"], 1);
    assert_eq!(res["click_tier"], 2);
    assert_eq!(res["click_takeover"], false);
    assert!(
        res["changed_ratio"].as_f64().unwrap() > 0.15,
        "Expected ColorPanel change (>15%), got {}",
        res["changed_ratio"]
    );
    assert!(res["diff_bbox"].is_array());
    assert_eq!(res["status_text"], "STATE: WCU_VERIFIED");
    assert_eq!(res["box_after_set"], "WCU_VERIFIED");
    assert_eq!(res["close_ok"], true);
    assert!(
        res["closed_err"]
            .as_str()
            .unwrap()
            .contains("window_closed")
    );
}

/// Live Maya 2024 E2E verification (attaches to a running Maya 2024 window on `WinSta0\Default`,
/// locates the pure borderless OpenGL Viewport via `img_scan_bounds`, locates the Move Tool Y-axis
/// via `img_find_color`, performs a background Tier 2 `win_drag` + `img_diff` verification, and
/// exports a pure borderless viewport PNG via `img_crop` + `img_save` with border pixel checks).
///
/// Run with: `cargo test --test win32_e2e_tests maya_2024_live_e2e -- --ignored --nocapture`
#[test]
#[ignore = "Requires a running Autodesk Maya 2024 window on WinSta0\\Default"]
fn maya_2024_live_e2e() {
    let mut mcp = McpHarness::start();

    let maya_code = r#"
import time
wins = win_list(title="Autodesk Maya") or win_list(process="maya.exe")
if not wins:
    raise RuntimeError("No running Maya 2024 window found on WinSta0\\Default. Launch C:\\Program Files\\Autodesk\\Maya2024\\bin\\maya.exe via app_launch first.")
maya = min(wins, key=lambda w: w["rect"]["x"])

hwnd = maya["hwnd"]
info = win_info(hwnd)
if info["minimized"]:
    raise RuntimeError(f"Maya window is minimized: {info}")

before = win_capture(hwnd)
img_b = before["img_id"]
w = before["width"]
h = before["height"]

# 1. Locate slate-blue OpenGL viewport bounds via win_children / pixel edge scan
probe_x = int(w * 0.50)
for frac in [0.50, 0.45, 0.55, 0.40, 0.60]:
    cand_x = int(w * frac)
    px = img_pixel(img_b, cand_x, int(h * 0.82))
    if px[2] - px[0] >= 4:
        probe_x = cand_x
        break

low_y = int(h * 0.82)
vp_left = probe_x
while vp_left > 0 and img_pixel(img_b, vp_left - 1, low_y)[2] - img_pixel(img_b, vp_left - 1, low_y)[0] >= 4:
    vp_left -= 1
vp_right = probe_x
while vp_right < w - 1 and img_pixel(img_b, vp_right + 1, low_y)[2] - img_pixel(img_b, vp_right + 1, low_y)[0] >= 4:
    vp_right += 1
vp_top = low_y
while vp_top > 0 and img_pixel(img_b, probe_x, vp_top - 1)[2] - img_pixel(img_b, probe_x, vp_top - 1)[0] >= 4:
    vp_top -= 1
vp_bottom = low_y
while vp_bottom < h - 1 and img_pixel(img_b, probe_x, vp_bottom + 1)[2] - img_pixel(img_b, probe_x, vp_bottom + 1)[0] >= 4:
    vp_bottom += 1

vp_x = vp_left
vp_y = vp_top
vp_w = vp_right - vp_left + 1
vp_h = vp_bottom - vp_top + 1
vp_rect = [vp_x, vp_y, vp_w, vp_h]

# 2. Find Move Tool green Y-axis arrowhead cluster inside the viewport (highest = smallest centroid[1])
green = img_find_color(img_b, [0, 255, 0], tolerance=90, region=vp_rect, min_pixels=40, max_clusters=5)
axis_used = "green_y"
if len(green["clusters"]) > 0:
    best = green["clusters"][0]
    for c in green["clusters"]:
        if c["centroid"][1] < best["centroid"][1]:
            best = c
    start_x = int(best["centroid"][0])
    start_y = int(best["centroid"][1])
    end_x = start_x
    end_y = max(vp_y + 20, start_y - 60)
else:
    # Fallback to red X-axis if green Y-axis is occluded/absent
    red = img_find_color(img_b, [255, 0, 0], tolerance=90, region=vp_rect, min_pixels=40, max_clusters=5)
    if len(red["clusters"]) == 0:
        raise RuntimeError(f"Neither green Y-axis nor red X-axis Move Tool gizmo found inside viewport {vp_rect}")
    axis_used = "red_x"
    best = red["clusters"][0]
    for c in red["clusters"]:
        if c["centroid"][0] > best["centroid"][0]:
            best = c
    start_x = int(best["centroid"][0])
    start_y = int(best["centroid"][1])
    end_x = min(vp_x + vp_w - 20, start_x + 60)
    end_y = start_y

# Execute background Tier 2 drag along the gizmo axis without stealing foreground focus
drag_res = win_drag(
    hwnd,
    start_x,
    start_y,
    end_x,
    end_y,
    button="left",
    steps=20,
    step_delay_ms=8,
    mode="background",
    expected_title="Maya",
)
time.sleep(0.25)

after = win_capture(hwnd)
img_a = after["img_id"]
diff = img_diff(img_b, img_a, region=vp_rect, threshold=10)

# Confirm gizmo arrowhead shifted after drag
green_after = img_find_color(img_a, [0, 255, 0], tolerance=90, region=vp_rect, min_pixels=40, max_clusters=5)
gizmo_after_centroid = None
if len(green_after["clusters"]) > 0:
    best_a = green_after["clusters"][0]
    for c in green_after["clusters"]:
        if c["centroid"][1] < best_a["centroid"][1]:
            best_a = c
    gizmo_after_centroid = best_a["centroid"]

# 3. Save pure borderless viewport directly via img_save(..., region=vp_rect)
saved = img_save(img_a, region=vp_rect)

# Verify edge pixels on the viewport rect are slate-blue (B - R >= 4), not neutral-gray Qt chrome
edge_samples = {
    "top": [img_pixel(img_a, vp_x + int(vp_w * f), vp_y) for f in [0.15, 0.35, 0.75, 0.85]],
    "bottom": [img_pixel(img_a, vp_x + int(vp_w * f), vp_y + vp_h - 1) for f in [0.15, 0.35, 0.75, 0.85]],
    "left": [img_pixel(img_a, vp_x, vp_y + int(vp_h * f)) for f in [0.15, 0.45, 0.75, 0.85]],
    "right": [img_pixel(img_a, vp_x + vp_w - 1, vp_y + int(vp_h * f)) for f in [0.15, 0.45, 0.75, 0.85]],
}
edge_b_minus_r_min = {}
for side, pixels in edge_samples.items():
    edge_b_minus_r_min[side] = min([p[2] - p[0] for p in pixels])

{
    "hwnd": maya["hwnd_hex"],
    "title": maya["title"],
    "window_size": [w, h],
    "viewport_rect": vp_rect,
    "axis_used": axis_used,
    "gizmo_start": [start_x, start_y],
    "gizmo_end": [end_x, end_y],
    "gizmo_after_centroid": gizmo_after_centroid,
    "drag_tier": drag_res["tier"],
    "drag_takeover": drag_res["takeover_used"],
    "changed_ratio": diff["changed_ratio"],
    "changed_pixels": diff["changed_pixels"],
    "diff_bbox": diff["bbox"],
    "saved_viewport_png": saved["path"],
    "saved_w": saved["width"],
    "saved_h": saved["height"],
    "edge_b_minus_r_min": edge_b_minus_r_min,
}
"#;

    let out = mcp.computer_exec(maya_code, 30_000);
    assert_eq!(out["ok"], true, "Maya 2024 E2E failed: {out:#}");
    let res = &out["result"];
    println!("Maya 2024 Live E2E output: {res:#}");

    assert_eq!(res["drag_tier"], 2);
    assert_eq!(res["drag_takeover"], false);
    assert!(
        res["changed_pixels"].as_u64().unwrap() > 0,
        "Expected viewport pixel changes after Move Tool drag"
    );
    assert!(
        res["changed_ratio"].as_f64().unwrap() > 0.0,
        "Expected positive changed_ratio after Move Tool drag"
    );
    assert!(res["saved_w"].as_u64().unwrap() > 200);
    assert!(res["saved_h"].as_u64().unwrap() > 200);
    assert!(std::path::Path::new(res["saved_viewport_png"].as_str().unwrap()).exists());

    for side in ["top", "bottom", "left", "right"] {
        let min_diff = res["edge_b_minus_r_min"][side]
            .as_i64()
            .expect("missing edge_b_minus_r_min entry");
        assert!(
            min_diff >= 4,
            "Neutral-gray Qt chrome bleed detected on {side} edge (min B-R = {min_diff})"
        );
    }
}
