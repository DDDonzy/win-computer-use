use win_computer_use::image_store::{
    ImageRegistry, NewImageParams, ViewRegistry, img_crop, img_for_ai, img_save,
};
use win_computer_use::types::Rect;
use win_computer_use::vision::{img_diff, img_find_color, img_pixel, img_scan_bounds, img_size};

fn make_image(
    reg: &mut ImageRegistry,
    w: u32,
    h: u32,
    fill: [u8; 4],
    win_off_x: i32,
    win_off_y: i32,
) -> String {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w * h) {
        rgba.extend_from_slice(&fill);
    }
    reg.insert(NewImageParams {
        width: w,
        height: h,
        rgba,
        hwnd: 0xABCD,
        origin_screen_x: 100 + win_off_x,
        origin_screen_y: 200 + win_off_y,
        window_offset_x: win_off_x,
        window_offset_y: win_off_y,
        dpi: 144,
        client_only: false,
        ..Default::default()
    })
    .unwrap()
    .img_id
}

fn paint_rect(rgba: &mut [u8], img_w: u32, x0: u32, y0: u32, rw: u32, rh: u32, color: [u8; 4]) {
    for y in y0..(y0 + rh) {
        for x in x0..(x0 + rw) {
            let idx = ((y * img_w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
}

#[test]
fn img_diff_identical_partial_bbox_region_and_threshold_filtering() {
    let mut reg = ImageRegistry::new();
    let id_a = make_image(&mut reg, 40, 30, [50, 50, 50, 255], 0, 0);

    let mut rgba_b = reg.get(&id_a).unwrap().rgba.clone();
    // Sub-threshold noise (+8 delta across a corner block)
    paint_rect(&mut rgba_b, 40, 1, 1, 4, 4, [58, 55, 52, 255]);

    let id_b_noise = reg
        .insert(NewImageParams {
            width: 40,
            height: 30,
            rgba: rgba_b.clone(),
            hwnd: 0xABCD,
            origin_screen_x: 100,
            origin_screen_y: 200,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 144,
            client_only: false,
            ..Default::default()
        })
        .unwrap()
        .img_id;

    // Identical diff => 0.0 ratio and no bbox
    let same = img_diff(reg.get(&id_a).unwrap(), reg.get(&id_a).unwrap(), None, 12).unwrap();
    assert_eq!(same.changed_ratio, 0.0);
    assert_eq!(same.changed_pixels, 0);
    assert_eq!(same.total_pixels, 1200);
    assert_eq!(same.bbox, None);

    // Threshold 12 filters out +8 delta noise completely
    let filtered = img_diff(
        reg.get(&id_a).unwrap(),
        reg.get(&id_b_noise).unwrap(),
        None,
        12,
    )
    .unwrap();
    assert_eq!(filtered.changed_pixels, 0);
    assert_eq!(filtered.changed_ratio, 0.0);
    assert_eq!(filtered.bbox, None);
    assert!(filtered.mean_delta > 0.0);

    // Lower threshold (5) detects the 4x4 noise block
    let low_thresh = img_diff(
        reg.get(&id_a).unwrap(),
        reg.get(&id_b_noise).unwrap(),
        None,
        5,
    )
    .unwrap();
    assert_eq!(low_thresh.changed_pixels, 16);
    assert_eq!(low_thresh.bbox, Some([1, 1, 4, 4]));

    // Add a real change block at [15, 10, 6, 4] (24 pixels)
    paint_rect(&mut rgba_b, 40, 15, 10, 6, 4, [200, 60, 50, 255]);
    let id_b_real = reg
        .insert(NewImageParams {
            width: 40,
            height: 30,
            rgba: rgba_b,
            hwnd: 0xABCD,
            origin_screen_x: 100,
            origin_screen_y: 200,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 144,
            client_only: false,
            ..Default::default()
        })
        .unwrap()
        .img_id;

    let real_diff = img_diff(
        reg.get(&id_a).unwrap(),
        reg.get(&id_b_real).unwrap(),
        None,
        12,
    )
    .unwrap();
    assert_eq!(real_diff.changed_pixels, 24);
    assert!((real_diff.changed_ratio - (24.0 / 1200.0)).abs() < 1e-9);
    assert_eq!(real_diff.bbox, Some([15, 10, 6, 4]));

    // Region-scoped diff inside [10, 8, 20, 10]
    let region_diff = img_diff(
        reg.get(&id_a).unwrap(),
        reg.get(&id_b_real).unwrap(),
        Some(Rect::new(10, 8, 20, 10)),
        12,
    )
    .unwrap();
    assert_eq!(region_diff.total_pixels, 200);
    assert_eq!(region_diff.changed_pixels, 24);
    assert_eq!(region_diff.bbox, Some([15, 10, 6, 4]));
}

#[test]
fn img_find_color_multi_cluster_centroid_min_pixels_and_sorting() {
    let mut rgba = vec![20u8; 60 * 40 * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }

    // Small cluster: 3x2 = 6 pixels at (5..8, 4..6) -> centroid (6.0, 4.5)
    paint_rect(&mut rgba, 60, 5, 4, 3, 2, [240, 30, 30, 255]);
    // Large cluster: 5x4 = 20 pixels at (30..35, 20..24) -> centroid (32.0, 21.5)
    paint_rect(&mut rgba, 60, 30, 20, 5, 4, [245, 25, 35, 255]);
    // Medium cluster: 4x3 = 12 pixels at (45..49, 10..13) -> centroid (46.5, 11.0)
    paint_rect(&mut rgba, 60, 45, 10, 4, 3, [238, 32, 28, 255]);
    // Noise: 2 pixels at (2, 35)
    paint_rect(&mut rgba, 60, 2, 35, 2, 1, [240, 30, 30, 255]);

    let mut reg = ImageRegistry::new();
    let id = reg
        .insert(NewImageParams {
            width: 60,
            height: 40,
            rgba,
            hwnd: 0,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            ..Default::default()
        })
        .unwrap()
        .img_id;

    let res = img_find_color(reg.get(&id).unwrap(), [240, 30, 30], 10, None, 5, 10).unwrap();
    // Total matching pixels = 6 + 20 + 12 + 2 = 40
    assert_eq!(res.count, 40);
    // Noise cluster (2 px) filtered out by min_pixels=5 -> 3 clusters sorted descending
    assert_eq!(res.clusters.len(), 3);
    assert_eq!(res.clusters[0].count, 20);
    assert_eq!(res.clusters[0].bbox, [30, 20, 5, 4]);
    assert!((res.clusters[0].centroid[0] - 32.0).abs() < 1e-6);
    assert!((res.clusters[0].centroid[1] - 21.5).abs() < 1e-6);

    assert_eq!(res.clusters[1].count, 12);
    assert_eq!(res.clusters[1].bbox, [45, 10, 4, 3]);
    assert!((res.clusters[1].centroid[0] - 46.5).abs() < 1e-6);
    assert!((res.clusters[1].centroid[1] - 11.0).abs() < 1e-6);

    assert_eq!(res.clusters[2].count, 6);
    assert_eq!(res.clusters[2].bbox, [5, 4, 3, 2]);
    assert!((res.clusters[2].centroid[0] - 6.0).abs() < 1e-6);
    assert!((res.clusters[2].centroid[1] - 4.5).abs() < 1e-6);

    // max_clusters cap works
    let capped = img_find_color(reg.get(&id).unwrap(), [240, 30, 30], 10, None, 5, 2).unwrap();
    assert_eq!(capped.clusters.len(), 2);
    assert_eq!(capped.clusters[0].count, 20);
    assert_eq!(capped.clusters[1].count, 12);
}

#[test]
fn img_scan_bounds_extracts_uniform_viewport_with_dark_borders_and_center_obstacle() {
    // 100x80 dark Qt-style outer frame [28, 28, 32, 255]
    let mut rgba = vec![28u8; 100 * 80 * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[2] = 32;
        px[3] = 255;
    }

    // Neutral-gray viewport [110, 112, 114, 255] at [15, 12, 70, 56] -> right=84, bottom=67
    paint_rect(&mut rgba, 100, 15, 12, 70, 56, [110, 112, 114, 255]);

    // Place a center 3D geometry / gizmo obstacle inside [42, 34, 16, 12]
    paint_rect(&mut rgba, 100, 42, 34, 16, 12, [220, 80, 60, 255]);

    let mut reg = ImageRegistry::new();
    let id = reg
        .insert(NewImageParams {
            width: 100,
            height: 80,
            rgba,
            hwnd: 0x5555,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            ..Default::default()
        })
        .unwrap()
        .img_id;

    // Scan starting inside uniform viewport at (30, 40) even though horizontal line crosses obstacle!
    let b = img_scan_bounds(reg.get(&id).unwrap(), 30, 40, "uniform", 8, None).unwrap();
    assert_eq!(b.left, 15);
    assert_eq!(b.top, 12);
    assert_eq!(b.right, 84);
    assert_eq!(b.bottom, 67);
    assert_eq!(b.width, 70);
    assert_eq!(b.height, 56);
    assert_eq!(b.bbox, [15, 12, 70, 56]);

    // Verify border_color mode targeting the dark outer frame [28, 28, 32]
    let b2 = img_scan_bounds(
        reg.get(&id).unwrap(),
        30,
        40,
        "border_color",
        6,
        Some([28, 28, 32]),
    )
    .unwrap();
    assert_eq!(b2.bbox, [15, 12, 70, 56]);
}

#[test]
fn img_for_ai_downscale_and_view_to_physical_roundtrip_within_1px_across_scales_and_roi() {
    let mut reg = ImageRegistry::new();
    let mut views = ViewRegistry::new();

    // Simulate a 1200x900 window capture at window offset (0, 0)
    let id_full = make_image(&mut reg, 1200, 900, [90, 100, 110, 255], 0, 0);
    assert_eq!(img_size(reg.get(&id_full).unwrap()), [1200, 900]);
    assert_eq!(
        img_pixel(reg.get(&id_full).unwrap(), 10, 10).unwrap(),
        [90, 100, 110, 255]
    );

    // 1.0x scale with ROI crop via img_crop (offset [120, 80], size 600x450)
    let cropped = img_crop(&mut reg, &id_full, 120, 80, 600, 450).unwrap();
    assert_eq!(cropped.window_offset_x, 120);
    assert_eq!(cropped.window_offset_y, 80);

    let temp_dir = std::env::temp_dir().join("win-computer-use-test-vision");
    let _ = std::fs::create_dir_all(&temp_dir);

    let p_1x_path = temp_dir.join("p_1x.png");
    let p_1x = img_for_ai(
        &reg,
        &mut views,
        &cropped.img_id,
        None,
        600,
        Some(p_1x_path.to_str().unwrap()),
        Some("1x roi"),
    )
    .unwrap();
    assert_eq!(p_1x.width, 600);
    assert_eq!(p_1x.height, 450);
    assert!((p_1x.scale_x - 1.0).abs() < 1e-9);
    // Exact 1:1 round-trip
    assert_eq!(
        views.view_to_physical(&p_1x.view_id, 0.0, 0.0).unwrap(),
        [120, 80]
    );
    assert_eq!(
        views.view_to_physical(&p_1x.view_id, 250.0, 175.0).unwrap(),
        [370, 255]
    );

    // 0.5x downscale on full 1200x900 (max_dim = 600 -> 600x450)
    let p_half_path = temp_dir.join("p_half.png");
    let p_half = img_for_ai(
        &reg,
        &mut views,
        &id_full,
        None,
        600,
        Some(p_half_path.to_str().unwrap()),
        Some("0.5x full"),
    )
    .unwrap();
    assert_eq!(p_half.width, 600);
    assert_eq!(p_half.height, 450);
    assert!((p_half.scale_x - 0.5).abs() < 1e-6);

    for (phys_x, phys_y) in [(0, 0), (101, 51), (600, 450), (1199, 899)] {
        let px = (phys_x as f64 + 0.5) * p_half.scale_x - 0.5;
        let py = (phys_y as f64 + 0.5) * p_half.scale_y - 0.5;
        let [rx, ry] = views.view_to_physical(&p_half.view_id, px, py).unwrap();
        assert!(
            (rx - phys_x).abs() <= 1 && (ry - phys_y).abs() <= 1,
            "0.5x roundtrip error > 1px: orig=({phys_x},{phys_y}) got=({rx},{ry})"
        );
    }

    // ~0.333x downscale with an explicit ROI region [150, 90, 900, 600] -> max_dim = 300 -> 300x200
    let p_third_path = temp_dir.join("p_third.png");
    let p_third = img_for_ai(
        &reg,
        &mut views,
        &id_full,
        Some(Rect::new(150, 90, 900, 600)),
        300,
        Some(p_third_path.to_str().unwrap()),
        Some("0.333x roi"),
    )
    .unwrap();
    assert_eq!(p_third.width, 300);
    assert_eq!(p_third.height, 200);
    assert!((p_third.scale_x - (1.0 / 3.0)).abs() < 1e-6);

    for (win_x, win_y) in [(150, 90), (450, 300), (750, 500), (1048, 688)] {
        let local_x = (win_x - 150) as f64;
        let local_y = (win_y - 90) as f64;
        let px = (local_x + 0.5) * p_third.scale_x - 0.5;
        let py = (local_y + 0.5) * p_third.scale_y - 0.5;
        let [rx, ry] = views.view_to_physical(&p_third.view_id, px, py).unwrap();
        assert!(
            (rx - win_x).abs() <= 1 && (ry - win_y).abs() <= 1,
            "0.333x ROI roundtrip error > 1px: orig=({win_x},{win_y}) got=({rx},{ry})"
        );
    }

    // View HWND guardrail rejects mismatched HWND
    assert!(
        views
            .view_to_physical_for_hwnd(&p_third.view_id, 0xABCD, 10.0, 10.0)
            .is_ok()
    );
    let mismatch = views.view_to_physical_for_hwnd(&p_third.view_id, 0x9999, 10.0, 10.0);
    assert_eq!(mismatch.unwrap_err().code, "view_hwnd_mismatch");

    // img_save writes valid PNG bytes
    let save_path = temp_dir.join("saved_crop.png");
    let (saved_p, sw, sh, bytes) =
        img_save(&reg, &cropped.img_id, Some(save_path.to_str().unwrap())).unwrap();
    assert_eq!(sw, 600);
    assert_eq!(sh, 450);
    assert!(bytes > 0);
    assert!(std::path::Path::new(&saved_p).exists());

    let _ = std::fs::remove_dir_all(&temp_dir);
}
