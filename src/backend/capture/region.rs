use super::{
    Compositor, Cursor, GrimOutput, Monitor, Monitors, OutputTransform, Rect, run, scale_screen,
};
use crate::options::CaptureRegion;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;

fn intersection((x, y, w, h): Rect, (ox, oy, ow, oh): Rect) -> Option<Rect> {
    let left = x.max(ox);
    let top = y.max(oy);
    let right = (i64::from(x) + i64::from(w)).min(i64::from(ox) + i64::from(ow));
    let bottom = (i64::from(y) + i64::from(h)).min(i64::from(oy) + i64::from(oh));
    let width = u32::try_from(right - i64::from(left)).ok()?;
    let height = u32::try_from(bottom - i64::from(top)).ok()?;
    (width > 0 && height > 0).then_some((left, top, width, height))
}

fn sway_rect(value: &Value) -> Result<Rect> {
    #[derive(Deserialize)]
    struct Geometry {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    }
    let r = Geometry::deserialize(value).context("Invalid Sway rectangle")?;
    Ok((r.x, r.y, r.width, r.height))
}

fn sway_window(tree: &Value) -> Result<Rect> {
    fn focused(node: &Value) -> Option<&Value> {
        if node["focused"] == true
            && !matches!(node["type"].as_str(), Some("workspace" | "root" | "output"))
        {
            return Some(node);
        }
        ["nodes", "floating_nodes"]
            .into_iter()
            .filter_map(|key| node[key].as_array())
            .flatten()
            .find_map(focused)
    }
    sway_rect(&focused(tree).context("No focused Sway window")?["rect"])
}

fn hyprland_window(window: &Value) -> Result<Rect> {
    let [x, y] = <[i32; 2]>::deserialize(&window["at"]).context("No active Hyprland window")?;
    let [w, h] =
        <[u32; 2]>::deserialize(&window["size"]).context("Invalid Hyprland window size")?;
    Ok((x, y, w, h))
}

impl<'a> GrimOutput<'a> {
    pub(super) fn new(compositor: Compositor, name: &'a str, (x, y, w, h): Rect) -> Result<Self> {
        ensure!(
            (1..=65536).contains(&w) && (1..=65536).contains(&h),
            "Invalid monitor size"
        );
        Ok(Self {
            compositor,
            name,
            rect: (x, y, w, h),
            output_scale: 1.0,
            transform: OutputTransform::Normal,
            pinned: false,
        })
    }

    pub(super) fn monitor(self) -> Result<Monitor> {
        let (_, _, w, h) = self.rect;
        Ok(Monitor::grim_output(self, self.rect, scale_screen(w, h)?))
    }

    pub(super) fn select(outputs: &[Self], selector: &str) -> Result<Self> {
        let selector = selector.trim();
        outputs
            .iter()
            .find(|o| o.name.eq_ignore_ascii_case(selector))
            .or_else(|| outputs.get(selector.parse::<usize>().ok()?.checked_sub(1)?))
            .map(|output| Self {
                pinned: true,
                ..*output
            })
            .with_context(|| {
                format!(
                    "Monitor {selector:?} not found; available monitors: {}",
                    outputs
                        .iter()
                        .map(|o| o.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

impl Monitor {
    fn sway_outputs(list: &Value) -> Result<Vec<GrimOutput<'_>>> {
        list.as_array()
            .context("Invalid Sway outputs")?
            .iter()
            .filter(|v| v["active"] == true)
            .map(|v| {
                let name = v["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("Missing Sway output name")?;
                let mut output = GrimOutput::new(Compositor::Sway, name, sway_rect(&v["rect"])?)?;
                output.output_scale = v["scale"].as_f64().unwrap_or(1.0);
                output.transform = match v["transform"].as_str().unwrap_or("normal") {
                    "normal" => OutputTransform::Normal,
                    "90" => OutputTransform::Rotate90,
                    "180" => OutputTransform::Rotate180,
                    "270" => OutputTransform::Rotate270,
                    "flipped" => OutputTransform::Flipped,
                    "flipped-90" => OutputTransform::Flipped90,
                    "flipped-180" => OutputTransform::Flipped180,
                    "flipped-270" => OutputTransform::Flipped270,
                    other => bail!("Invalid Sway transform {other:?}"),
                };
                Ok(output)
            })
            .collect()
    }

    pub(super) fn sway(list: &Value, monitors: &Monitors) -> Result<Self> {
        let outputs = Self::sway_outputs(list)?;
        Self::choose_output(list, &outputs, monitors)
    }

    pub(super) fn choose_output(
        list: &Value,
        outputs: &[GrimOutput<'_>],
        monitors: &Monitors,
    ) -> Result<Self> {
        let output = Self::select_output(list, outputs, monitors)?;
        if matches!(monitors, Monitors::All) && outputs.len() > 1 {
            let shown = outputs.iter().map(|o| (o.name, o.rect)).collect::<Vec<_>>();
            return Self::layout(output.compositor, &shown, output.name);
        }
        output.monitor()
    }

    fn select_output<'a>(
        list: &Value,
        outputs: &[GrimOutput<'a>],
        monitors: &Monitors,
    ) -> Result<GrimOutput<'a>> {
        if let Monitors::Select(name) = monitors {
            return GrimOutput::select(outputs, name);
        }
        let focused = list
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["focused"] == true)
            .and_then(|v| v["name"].as_str());
        outputs
            .iter()
            .find(|o| Some(o.name) == focused)
            .or_else(|| outputs.first())
            .copied()
            .context("No active output")
    }

    pub(crate) async fn detect_region(
        compositor: Compositor,
        monitors: &Monitors,
        region: CaptureRegion,
    ) -> Result<Self> {
        use CaptureRegion::*;
        ensure!(
            matches!(
                compositor,
                Compositor::Hyprland | Compositor::Sway | Compositor::Niri | Compositor::Umbriel
            ),
            "Capture regions require Hyprland, Sway, Niri or Umbriel"
        );
        let rect = match region {
            Full => return Self::detect_with(compositor, monitors).await,
            Left | Center | Right => None,
            Rect {
                x,
                y,
                width,
                height,
            } => Some((x, y, width, height)),
            Active => Some(match compositor {
                Compositor::Hyprland => hyprland_window(&serde_json::from_str(
                    &run("hyprctl", &["activewindow", "-j"]).await?,
                )?)?,
                Compositor::Sway => sway_window(&serde_json::from_str(
                    &run("swaymsg", &["-t", "get_tree"]).await?,
                )?)?,
                _ => bail!("Active window capture requires Hyprland or Sway"),
            }),
        };
        let list;
        let niri;
        let outputs = match compositor {
            Compositor::Hyprland => {
                list = serde_json::from_str(&run("hyprctl", &["monitors", "-j"]).await?)?;
                Self::hyprland_outputs(&list)?
            }
            Compositor::Sway => {
                list = serde_json::from_str(
                    &run("swaymsg", &["-t", "get_outputs"])
                        .await
                        .context("Capture regions require swaymsg output geometry")?,
                )?;
                Self::sway_outputs(&list)?
            }
            Compositor::Niri => {
                if rect.is_none() && monitors.is_primary_or_focused() {
                    let target = Self::focused_output().await?;
                    if !target.is_null()
                        && let Some(output) = Self::niri(&target, None)?
                    {
                        return output.slice(region);
                    }
                }
                list = Value::Null;
                niri = serde_json::from_str(&run("niri", &["msg", "-j", "outputs"]).await?)?;
                Self::enabled_outputs(&niri)?
            }
            Compositor::Umbriel => {
                list = serde_json::from_str(&run("umbriel", &["outputs", "--json"]).await?)?;
                Self::umbriel_outputs(&list)?
            }
            _ => unreachable!(),
        };
        if let Some(rect) = rect {
            Self::resolve_rect(&outputs, monitors, rect, region == Active)
        } else {
            Self::select_output(&list, &outputs, monitors)?.slice(region)
        }
    }

    fn resolve_rect(
        outputs: &[GrimOutput<'_>],
        monitors: &Monitors,
        rect: Rect,
        active: bool,
    ) -> Result<Self> {
        let selected = match monitors {
            Monitors::Select(name) => Some(GrimOutput::select(outputs, name)?),
            _ => None,
        };
        let candidates = selected.as_ref().map_or(outputs, std::slice::from_ref);
        let (output, crop) = candidates.iter()
            .filter_map(|o| Some((o, intersection(rect, o.rect)?)))
            .filter(|(_, crop)| active || *crop == rect)
            .max_by_key(|(_, (_, _, w, h))| u64::from(*w) * u64::from(*h))
            .with_context(|| {
                let bounds = outputs.iter().map(|o| {
                    let (x, y, w, h) = o.rect;
                    format!("{} {x},{y} {w}x{h}", o.name)
                }).collect::<Vec<_>>().join("; ");
                let (x, y, w, h) = rect;
                format!("Cannot share region {x},{y} {w}x{h} on a single output (--monitors {monitors}); available outputs: {bounds}")
            })?;
        ensure!(
            crop.2 >= 64 && crop.3 >= 64,
            "Visible region must be at least 64x64"
        );
        output.crop(crop)
    }
}

impl GrimOutput<'_> {
    fn slice(self, region: CaptureRegion) -> Result<Monitor> {
        let (x, y, w, h) = self.rect;
        let width = ((f64::from(h) * 16.0 / 9.0).round() as u32).clamp(1, w);
        let dx = match region {
            CaptureRegion::Left => 0,
            CaptureRegion::Center => (w - width) / 2,
            CaptureRegion::Right => w - width,
            _ => unreachable!(),
        };
        self.crop((
            x.checked_add_unsigned(dx)
                .context("Invalid region origin")?,
            y,
            width,
            h,
        ))
    }

    fn crop(mut self, rect @ (_, _, width, height): Rect) -> Result<Monitor> {
        self.pinned = true;
        Ok(Monitor::grim_output(
            self,
            rect,
            scale_screen(width, height)?,
        ))
    }
}

impl Monitor {
    pub fn crop_in_output(&self) -> Option<Rect> {
        let output = self.output_rect?;
        let rect @ (x, y, w, h) = self.logical_rect?;
        if rect == output || intersection(output, rect)? != rect {
            return None;
        }
        Some((x.checked_sub(output.0)?, y.checked_sub(output.1)?, w, h))
    }

    pub(crate) fn virtual_pointer_transform(&self) -> OutputTransform {
        // wlroots quarter turns run opposite to Smithay's inverse_transform convention.
        use OutputTransform::*;
        match (self.compositor, self.transform) {
            (Compositor::Sway, Rotate90) => Rotate270,
            (Compositor::Sway, Rotate270) => Rotate90,
            (Compositor::Sway, Flipped90) => Flipped270,
            (Compositor::Sway, Flipped270) => Flipped90,
            _ => self.transform,
        }
    }

    pub fn virtual_pointer_motion(&self, cursor: Cursor) -> (u32, u32, u32, u32) {
        if let Some((ox, oy, ow, oh)) = self.output_rect
            && self.crop_in_output().is_some()
        {
            let (x, y) = self.position(cursor);
            let local = |v: i32, origin: i32, size: u32| {
                v.saturating_sub(origin).clamp(0, size as i32 - 1) as u32
            };
            (local(x, ox, ow), local(y, oy, oh), ow, oh)
        } else {
            (cursor.x, cursor.y, self.screen.width, self.screen.height)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::GrimCrop;
    use super::*;
    use serde_json::json;

    #[test]
    fn hyprland_center_crop_accepts_fractional_grim_sizes() -> Result<()> {
        for (reported, native) in [
            (1.33, 160.0 / 120.0),
            (1.07, 128.0 / 120.0),
            (1.67, 200.0 / 120.0),
            (1.33333337, 1.33333337),
        ] {
            let list = json!([{"name":"DP-1","width":5120,"height":1440,"scale":reported}]);
            let monitor = Monitor::hyprland_outputs(&list)?[0].slice(CaptureRegion::Center)?;
            let crop = GrimCrop::new(&monitor).unwrap();
            assert_eq!(monitor.output_scale, native);
            let pixels = |physical: f64| ((physical / native).round() * crop.scale) as u32;
            let frame = (pixels(5120.0), pixels(1440.0));
            let (x, y, w, h) = crop.pixels(frame)?;
            assert!(x.abs_diff(640) <= 1 && w.abs_diff(1280) <= 1);
            assert_eq!((y, h), (0, frame.1));
        }
        Ok(())
    }

    #[test]
    fn hyprland_explicit_crop_resolves_ambiguous_scale_steps() -> Result<()> {
        let rect = (100, 100, 800, 600);
        for (width, height, reported, native, (w, h), expected) in [
            (3840, 2160, 1.88, 1.875, (2048, 1152), (120, 120, 960, 720)),
            (2880, 1800, 1.12, 1.125, (2560, 1600), (113, 113, 900, 675)),
            (2256, 1504, 1.18, 1.175, (1920, 1280), (118, 118, 940, 705)),
        ] {
            let list = json!([{"name":"DP-1","width":width,"height":height,"scale":reported}]);
            let outputs = Monitor::hyprland_outputs(&list)?;
            let monitor = Monitor::resolve_rect(&outputs, &Monitors::Focused, rect, false)?;
            assert_eq!(monitor.output_scale, native);
            assert_eq!(monitor.output_rect, Some((0, 0, w, h)));
            assert_eq!(monitor.logical_rect, Some(rect));
            let crop = GrimCrop::new(&monitor).unwrap();
            let pixels = |logical| (f64::from(logical) * crop.scale) as u32;
            assert_eq!(crop.pixels((pixels(w), pixels(h)))?, expected);
        }
        Ok(())
    }

    #[test]
    fn niri_crop_accepts_one_logical_pixel_of_fractional_rounding() -> Result<()> {
        let target = json!({"name":"DP-1","logical":{
            "x":0,"y":0,"width":1706,"height":960,"scale":1.5,"transform":"Normal"
        }});
        let monitor = Monitor::niri(&target, None)?
            .unwrap()
            .crop((0, 0, 400, 200))?;
        let crop = GrimCrop::new(&monitor).unwrap();
        let pixels = |logical: f64| (logical * crop.scale) as u32;
        let frame = (pixels(1707.0), pixels(960.0));
        assert_eq!(crop.pixels(frame)?, (0, 0, 600, 300));
        assert!(crop.pixels((2562, 1440)).is_ok());
        assert!(crop.pixels((2563, 1440)).is_err());
        assert!(crop.pixels((frame.1, frame.0)).is_err());
        Ok(())
    }

    #[test]
    fn small_crops_stop_at_the_native_output_scale() -> Result<()> {
        for (scale, frame, size) in [
            (1.0, (1920, 1080), (400, 200)),
            (1.5, (2880, 1620), (600, 300)),
        ] {
            let list = json!([{"active":true,"name":"DP-1","scale":scale,
                "rect":{"x":0,"y":0,"width":1920,"height":1080}}]);
            let monitor = Monitor::sway_outputs(&list)?[0].crop((0, 0, 400, 200))?;
            let crop = GrimCrop::new(&monitor).unwrap();
            assert_eq!(crop.scale, scale);
            assert_eq!(crop.pixels(frame)?, (0, 0, size.0, size.1));
        }
        Ok(())
    }

    #[test]
    fn slices_use_logical_width_and_preserve_non_ultrawide_outputs() -> Result<()> {
        for (width, height, expected, shift) in [
            (5120, 1440, 2560, 1280),
            (3440, 1440, 2560, 440),
            (1920, 1080, 1920, 0),
            (1080, 1920, 1080, 0),
        ] {
            let rect = (0, 1080, width, height);
            let output = GrimOutput::new(Compositor::Hyprland, "DP-1", rect)?;
            for (region, x) in [
                (CaptureRegion::Left, 0),
                (CaptureRegion::Center, shift),
                (CaptureRegion::Right, shift * 2),
            ] {
                let m = output.slice(region)?;
                assert_eq!(m.output_rect, Some(rect));
                assert_eq!(m.logical_rect, Some((x, 1080, expected, height)));
                assert_eq!(
                    m.crop_in_output(),
                    (width != expected).then_some((x, 0, expected, height))
                );
                assert_eq!(*m.dimensions.read().unwrap(), (expected, height));
                if shift != 0 {
                    assert_eq!((m.screen.width, m.screen.height), (1280, 720));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn pointer_uses_desktop_for_warps_and_output_for_virtual_motion() -> Result<()> {
        let output = GrimOutput::new(Compositor::Hyprland, "DP-1", (0, 1080, 5120, 1440))?;
        let m = output.slice(CaptureRegion::Center)?;
        for (x, y, sx, sy) in [
            (0, 0, 1280, 1080),
            (1279, 0, 3838, 1080),
            (640, 360, 2560, 1800),
            (0, 719, 1280, 2518),
            (1279, 719, 3838, 2518),
        ] {
            let c = Cursor { x, y };
            assert_eq!(m.position(c), (sx, sy));
            assert_eq!(
                m.virtual_pointer_motion(c),
                (sx as u32, (sy - 1080) as u32, 5120, 1440)
            );
        }
        let full = output.monitor()?;
        assert_eq!(
            full.virtual_pointer_motion(Cursor { x: 5, y: 9 }),
            (5, 9, 2560, 720)
        );
        Ok(())
    }

    #[test]
    fn sway_selects_active_outputs_and_crops_in_rotated_logical_space() -> Result<()> {
        let list = json!([
            {"active":false,"name":"off"},
            {"active":true,"name":"vertical","transform":"90","rect":{"x":-1080,"y":-100,"width":1080,"height":1920}},
            {"active":true,"name":"wide","focused":true,"rect":{"x":0,"y":0,"width":5120,"height":1440}}
        ]);
        assert_eq!(
            Monitor::sway(&list, &Monitors::Focused)?.output.as_deref(),
            Some("wide")
        );
        assert_eq!(Monitor::sway(&list, &Monitors::All)?.output_rect, None);
        let outputs = Monitor::sway_outputs(&list)?;
        let rect = (-900, 500, 720, 720);
        for selection in [
            Monitors::Primary,
            Monitors::Focused,
            Monitors::Select("1".into()),
        ] {
            let m = Monitor::resolve_rect(&outputs, &selection, rect, false)?;
            assert_eq!(m.output.as_deref(), Some("vertical"));
            assert_eq!(m.transform, OutputTransform::Rotate90);
            assert_eq!(m.virtual_pointer_transform(), OutputTransform::Rotate270);
            assert_eq!(m.crop_in_output(), Some((180, 600, 720, 720)));
            for n in [0, 360, 719] {
                let c = Cursor { x: n, y: n };
                assert_eq!(m.position(c), (-900 + n as i32, 500 + n as i32));
                assert_eq!(m.virtual_pointer_motion(c), (180 + n, 600 + n, 1080, 1920));
            }
        }
        assert!(
            Monitor::resolve_rect(&outputs, &Monitors::Select("wide".into()), rect, false).is_err()
        );
        for x in [-50, 5200, i32::MAX - 100] {
            let error =
                Monitor::resolve_rect(&outputs, &Monitors::Focused, (x, 0, 100, 100), false)
                    .err()
                    .unwrap()
                    .to_string();
            assert!(
                error.contains(&format!("{x},0 100x100"))
                    && error.contains("vertical -1080,-100 1080x1920")
                    && error.contains("wide 0,0 5120x1440")
            );
        }
        Ok(())
    }

    #[test]
    fn video_limits_apply_only_to_shared_geometry() -> Result<()> {
        let list = json!([
            {"active":true,"name":"strip","focused":true,"rect":{"x":0,"y":0,"width":16384,"height":720}},
            {"active":true,"name":"main","rect":{"x":0,"y":720,"width":1920,"height":1080}}
        ]);
        assert!(Monitor::sway(&list, &Monitors::Focused).is_err());
        let named = Monitor::sway(&list, &Monitors::Select("main".into()))?;
        assert_eq!(named.output.as_deref(), Some("main"));
        let outputs = Monitor::sway_outputs(&list)?;
        let rect = (7552, 0, 1280, 720);
        assert_eq!(
            outputs[0].slice(CaptureRegion::Center)?.logical_rect,
            Some(rect)
        );
        let cropped = Monitor::resolve_rect(&outputs, &Monitors::Focused, rect, false)?;
        assert_eq!(cropped.logical_rect, Some(rect));
        Ok(())
    }

    #[test]
    fn active_windows_clip_to_largest_intersection_or_selected_output() -> Result<()> {
        let outputs = [
            GrimOutput::new(Compositor::Hyprland, "A", (-1920, 0, 1920, 1080))?,
            GrimOutput::new(Compositor::Hyprland, "B", (0, 0, 1920, 1080))?,
        ];
        let hypr = hyprland_window(&json!({"at":[-200,-10],"size":[900,500]}))?;
        let sway = sway_window(
            &json!({"nodes":[{"floating_nodes":[{"focused":true,"rect":{"x":-200,"y":-10,"width":900,"height":500}}]}]}),
        )?;
        assert_eq!(hypr, sway);
        for (selection, rect) in [
            (Monitors::Focused, (0, 0, 700, 490)),
            (Monitors::Select("A".into()), (-200, 0, 200, 490)),
        ] {
            assert_eq!(
                Monitor::resolve_rect(&outputs, &selection, hypr, true)?.logical_rect,
                Some(rect)
            );
        }
        assert!(
            Monitor::resolve_rect(&outputs, &Monitors::Focused, (1900, 0, 500, 500), true).is_err()
        );
        assert!(hyprland_window(&json!({})).is_err());
        assert!(sway_window(&json!({"focused":true,"type":"workspace"})).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_compositors_fail_before_capture() {
        for compositor in [
            Compositor::None,
            Compositor::X11,
            Compositor::GnomeWayland,
            Compositor::KdeWayland,
            Compositor::GenericWayland,
        ] {
            let err = Monitor::detect_region(compositor, &Monitors::Focused, CaptureRegion::Center)
                .await
                .err()
                .unwrap();
            assert!(err.to_string().contains("Hyprland, Sway, Niri or Umbriel"));
        }
        for compositor in [Compositor::Niri, Compositor::Umbriel] {
            let err = Monitor::detect_region(compositor, &Monitors::Focused, CaptureRegion::Active)
                .await
                .err()
                .unwrap();
            assert_eq!(
                err.to_string(),
                "Active window capture requires Hyprland or Sway"
            );
        }
    }
}
