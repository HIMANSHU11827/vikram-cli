//! `vikram-companion-v2`: Pure-Rust hybrid renderer for Vikram Companion v2.
//!
//! Combines the LED-matrix 3D Orb/Blob/Cursor/Minis with `tiny-skia` + `fontdue`
//! frosted glass surfaces (Notch capsule, Speech bubble, Research card, Ask bar,
//! Agent Home corner, and animated teal screen ink).

#![forbid(unsafe_code)]

pub mod charts;
pub mod ink3d;
pub mod orb;
pub mod surfaces;
pub mod text;
pub mod theme;
pub mod world_map;

use charts::{ChartCard, draw_chart_card};
use ink3d::{Part3D, draw_3d_card};
use orb::draw_body;
use surfaces::{
    AgentRow, InkShape, draw_agent_cursor, draw_agent_home, draw_ask_bar, draw_click_pulse,
    draw_close_button, draw_context_menu, draw_ink_shapes, draw_live_viewport, draw_notch_capsule,
    draw_orb_feedback, draw_question_card, draw_research_card, draw_sidebar_panel,
    draw_speech_bubble, fill_glass_rect, question_card_height,
};
use text::{draw_text, measure_lines};
use theme::{
    BodyForm, ClickPulse, Emote, HitAction, HitRect, Interaction, LiveViewport, Look, Mood,
    PlacementMode, QuestionPrompt, Rect, glass,
};
use tiny_skia::Pixmap;
use world_map::{MapHighlight, draw_world_map_card};

/// Complete visual state for one frame of Vikram Companion v2.
#[derive(Clone, Debug, Default)]
pub struct CompanionScene {
    pub mode: PlacementMode,
    pub form: BodyForm,
    pub look: Look,
    pub mood: Mood,
    pub emote: Emote,
    pub t: f32,
    pub voice_level: f32,
    pub orb_x: f32,
    pub orb_y: f32,
    pub orb_radius: f32,
    pub look_x: f32,
    pub look_y: f32,
    pub speech_text: String,
    pub status_tag: Option<String>,
    pub approval: Option<(String, String)>,
    pub ask_question: Option<QuestionPrompt>,
    pub research_title: Option<String>,
    pub research_items: Vec<String>,
    pub research_sources: Vec<String>,
    pub ask_bar_open: bool,
    pub ask_bar_draft: String,
    pub ask_bar_cursor: usize,
    pub ask_bar_pos: [f32; 2],
    pub bubble_dismissed: bool,
    pub connection_text: String,
    pub connection_ok: bool,
    pub menu_open: bool,
    pub menu_pos: [f32; 2],
    /// Human-readable permission posture label shown in the context menu.
    pub permission_label: String,
    /// Top-left position of the Notch capsule when dragged; `None` keeps it top-center.
    pub notch_pos: Option<[f32; 2]>,
    pub agents: Vec<AgentRow>,
    pub ink_shapes: Vec<InkShape>,
    pub guide_shapes: Vec<InkShape>,
    pub ink_progress: f32,
    /// Screen position of the agent's live pointer marker, when computer tools are acting.
    pub agent_cursor: Option<(f32, f32)>,
    pub model3d_title: Option<String>,
    pub model3d_parts: Vec<Part3D>,
    pub chart_card: Option<ChartCard>,
    pub map_card: Option<(String, Vec<MapHighlight>)>,
    pub live_viewport: Option<LiveViewport>,
    pub interaction: Interaction,
    pub click_pulse: Option<ClickPulse>,
}

/// Rendered premultiplied RGBA8888 frame + interactive hit regions for click-through.
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8888 bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
    pub hits: Vec<HitRect>,
}

/// Renders `scene` into a transparent `width × height` buffer.
pub fn render_scene(scene: &CompanionScene, width: u32, height: u32) -> RenderedFrame {
    let w = width.max(64);
    let h = height.max(64);
    let mut pixmap = Pixmap::new(w, h).expect("valid pixmap dimensions");
    let mut hits = Vec::new();
    let sw = w as f32;
    let sh = h as f32;

    if let Some((title, highlights)) = scene.map_card.as_ref() {
        let r = draw_world_map_card(
            &mut pixmap,
            (sw - 480.0) * 0.5,
            (sh - 320.0) * 0.45,
            480.0,
            320.0,
            title,
            highlights,
        );
        draw_close_button(
            &mut pixmap,
            r.x + r.w - 32.0,
            r.y + 6.0,
            HitAction::CloseOverlayCard,
            &scene.interaction,
            &mut hits,
        );
    }

    if let Some(chart) = scene.chart_card.as_ref() {
        let r = draw_chart_card(
            &mut pixmap,
            (sw - 440.0) * 0.5,
            (sh - 300.0) * 0.45,
            440.0,
            300.0,
            chart,
        );
        draw_close_button(
            &mut pixmap,
            r.x + r.w - 32.0,
            r.y + 6.0,
            HitAction::CloseOverlayCard,
            &scene.interaction,
            &mut hits,
        );
    }

    if !scene.model3d_parts.is_empty() {
        let r = draw_3d_card(
            &mut pixmap,
            (sw - 380.0) * 0.5,
            (sh - 320.0) * 0.45,
            380.0,
            320.0,
            scene.model3d_title.as_deref(),
            &scene.model3d_parts,
            scene.t,
        );
        draw_close_button(
            &mut pixmap,
            r.x + r.w - 32.0,
            r.y + 6.0,
            HitAction::CloseOverlayCard,
            &scene.interaction,
            &mut hits,
        );
    }

    if let Some(viewport) = scene.live_viewport.as_ref() {
        let card_h = 34.0
            + (352.0 / viewport.width.max(1) as f32 * 1.35).max(4.0)
                * viewport.height.max(1) as f32
            + 10.0;
        draw_live_viewport(
            &mut pixmap,
            24.0,
            (sh - card_h - 24.0).max(12.0),
            viewport,
            scene.look,
            &scene.interaction,
            &mut hits,
        );
    }

    if !scene.ink_shapes.is_empty() {
        draw_ink_shapes(&mut pixmap, &scene.ink_shapes, scene.ink_progress);
    }
    if !scene.guide_shapes.is_empty() {
        draw_ink_shapes(&mut pixmap, &scene.guide_shapes, 1.0);
    }
    if let Some((cx, cy)) = scene.agent_cursor {
        draw_agent_cursor(&mut pixmap, cx, cy);
    }

    let approval_ref = scene
        .approval
        .as_ref()
        .map(|(id, q)| (id.as_str(), q.as_str()));

    let capsule_rect = if matches!(scene.mode, PlacementMode::Notch | PlacementMode::Both) {
        Some(draw_notch_capsule(
            &mut pixmap,
            sw,
            sh,
            scene.notch_pos,
            scene.look,
            scene.mood,
            scene.emote,
            scene.t,
            scene.voice_level,
            &scene.speech_text,
            scene.status_tag.as_deref(),
            approval_ref,
            &scene.interaction,
            &mut hits,
        ))
    } else {
        None
    };

    match scene.mode {
        PlacementMode::Notch => {
            if let Some(capsule_rect) = capsule_rect
                && let Some(title) = scene.research_title.as_deref()
                && !scene.research_items.is_empty()
            {
                draw_research_card(
                    &mut pixmap,
                    (sw - 400.0) * 0.5,
                    capsule_rect.y + capsule_rect.h + 10.0,
                    title,
                    &scene.research_items,
                    &scene.research_sources,
                    scene.look,
                    &scene.interaction,
                    &mut hits,
                );
            }
        }
        PlacementMode::Sidebar => {
            draw_sidebar_panel(
                &mut pixmap,
                sw,
                sh,
                scene.look,
                scene.mood,
                scene.emote,
                scene.t,
                scene.voice_level,
                &scene.speech_text,
                scene.status_tag.as_deref(),
                approval_ref,
                &scene.interaction,
                &mut hits,
            );
        }
        PlacementMode::Cursor | PlacementMode::Docked | PlacementMode::Both => {
            let r = scene.orb_radius.clamp(22.0, 96.0);
            let cx = if scene.orb_x > 0.0 {
                scene.orb_x.clamp(r + 8.0, sw - r - 8.0)
            } else {
                sw - r - 28.0
            };
            let cy = if scene.orb_y > 0.0 {
                scene.orb_y.clamp(r + 8.0, sh - r - 8.0)
            } else {
                sh - r - 28.0
            };

            draw_body(
                &mut pixmap,
                cx,
                cy,
                r,
                scene.form,
                scene.look,
                scene.mood,
                scene.emote,
                scene.t,
                scene.voice_level,
                scene.look_x,
                scene.look_y,
            );
            hits.push(HitRect {
                rect: Rect::new(cx - r - 6.0, cy - r - 6.0, (r + 6.0) * 2.0, (r + 6.0) * 2.0),
                action: HitAction::Orb,
            });

            let bubble_text = if scene.bubble_dismissed {
                ""
            } else if !scene.speech_text.trim().is_empty() {
                scene.speech_text.as_str()
            } else {
                scene.status_tag.as_deref().unwrap_or("")
            };
            let bubble_rect = draw_speech_bubble(
                &mut pixmap,
                cx,
                cy - r - 4.0,
                sw,
                scene.look,
                scene.voice_level,
                scene.t,
                bubble_text,
                approval_ref,
                &scene.interaction,
                &mut hits,
            );

            if let Some(title) = scene.research_title.as_deref()
                && !scene.research_items.is_empty()
            {
                let est_h = (42.0 + scene.research_items.len().min(10) as f32 * 24.0 + 18.0)
                    .clamp(110.0, 460.0);
                let card_y = bubble_rect
                    .map(|b| (b.y - est_h - 14.0).max(16.0))
                    .unwrap_or_else(|| (cy - r - est_h - 24.0).max(16.0));
                let card_x = (sw - 420.0).max(16.0);
                draw_research_card(
                    &mut pixmap,
                    card_x,
                    card_y,
                    title,
                    &scene.research_items,
                    &scene.research_sources,
                    scene.look,
                    &scene.interaction,
                    &mut hits,
                );
            }
        }
    }

    if let Some(question) = scene.ask_question.as_ref() {
        let width = (sw - 80.0).clamp(280.0, 440.0);
        let height = question_card_height(&question.question, &question.choices, width);
        let card_x = ((sw - width) * 0.5).max(16.0);
        let card_y = if scene.ask_bar_open {
            (scene.ask_bar_pos[1] - height - 12.0).clamp(16.0, (sh - height - 16.0).max(16.0))
        } else {
            ((sh - height) * 0.34).max(16.0)
        };
        draw_question_card(
            &mut pixmap,
            card_x,
            card_y,
            width,
            &question.question,
            &question.choices,
            scene.look,
            &scene.interaction,
            &mut hits,
        );
    }

    if !scene.agents.is_empty() {
        draw_agent_home(
            &mut pixmap,
            sw,
            &scene.agents,
            scene.look,
            scene.t,
            &scene.interaction,
            &mut hits,
        );
    }

    draw_connection_pill(
        &mut pixmap,
        sh,
        &scene.connection_text,
        scene.connection_ok,
        scene.look,
    );

    if scene.ask_bar_open {
        let ax = scene.ask_bar_pos[0].clamp(16.0, (sw - 336.0).max(16.0));
        let ay = scene.ask_bar_pos[1].clamp(16.0, (sh - 56.0).max(16.0));
        draw_ask_bar(
            &mut pixmap,
            ax,
            ay,
            &scene.ask_bar_draft,
            scene.ask_bar_cursor,
            scene.look,
            &scene.interaction,
            &mut hits,
        );
    }

    if scene.menu_open {
        draw_context_menu(
            &mut pixmap,
            scene.menu_pos[0],
            scene.menu_pos[1],
            sw,
            sh,
            scene.mode,
            &scene.permission_label,
            scene.form,
            scene.look,
            &scene.interaction,
            &mut hits,
        );
    }

    if matches!(
        scene.mode,
        PlacementMode::Cursor | PlacementMode::Docked | PlacementMode::Both
    ) {
        let r = scene.orb_radius.clamp(22.0, 96.0);
        let cx = if scene.orb_x > 0.0 {
            scene.orb_x.clamp(r + 8.0, sw - r - 8.0)
        } else {
            sw - r - 28.0
        };
        let cy = if scene.orb_y > 0.0 {
            scene.orb_y.clamp(r + 8.0, sh - r - 8.0)
        } else {
            sh - r - 28.0
        };
        let orb_state = scene.interaction.state(&HitAction::Orb);
        draw_orb_feedback(&mut pixmap, cx, cy, r, scene.look, orb_state);
    }
    if let Some(pulse) = scene.click_pulse {
        draw_click_pulse(&mut pixmap, pulse, scene.look);
    }

    RenderedFrame {
        width: w,
        height: h,
        rgba: pixmap.take(),
        hits,
    }
}

fn draw_connection_pill(pixmap: &mut Pixmap, screen_h: f32, text: &str, ok: bool, look: Look) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let lines = vec![text.to_owned()];
    let (tw, th) = measure_lines(&lines, 11.5);
    let rect = Rect::new(
        12.0,
        (screen_h - th - 20.0).max(12.0),
        (tw + 24.0).max(120.0),
        th + 12.0,
    );
    fill_glass_rect(pixmap, rect, 10.0, glass::BG, glass::BORDER);
    let pal = look.palette();
    let col = if ok {
        [pal[3][0], pal[3][1], pal[3][2], 255]
    } else {
        [248, 130, 136, 255]
    };
    draw_text(pixmap, text, rect.x + 12.0, rect.y + 6.0, 11.5, col);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::MenuCmd;
    use orb::MiniPose;

    #[test]
    fn renders_docked_orb_bubble_card_and_agent_home_with_hits() {
        let scene = CompanionScene {
            mode: PlacementMode::Docked,
            form: BodyForm::Sphere,
            look: Look::Vikram,
            mood: Mood::Speaking,
            emote: Emote::Hype,
            t: 1.5,
            voice_level: 0.7,
            orb_radius: 44.0,
            speech_text: "Here is what I found for you!".into(),
            research_title: Some("SUMMARY".into()),
            research_items: vec!["First point".into(), "Second point".into()],
            research_sources: vec!["https://example.com".into()],
            agents: vec![AgentRow {
                id: "a1".into(),
                name: "Builder".into(),
                status: "running tests".into(),
                pose: MiniPose::Work,
                waiting_approval_id: Some("apv_1".into()),
                made_files: vec!["/tmp/index.html".into()],
            }],
            ink_shapes: vec![InkShape::Ring {
                cx: 200.0,
                cy: 200.0,
                r: 36.0,
            }],
            ink_progress: 1.0,
            ..CompanionScene::default()
        };
        let frame = render_scene(&scene, 1280, 720);
        assert_eq!(frame.rgba.len(), 1280 * 720 * 4);
        assert!(frame.rgba.iter().any(|&b| b != 0));
        assert!(frame.hits.iter().any(|h| h.action == HitAction::Orb));
        assert!(frame.hits.iter().any(|h| h.action == HitAction::CloseCard));
        assert!(
            frame
                .hits
                .iter()
                .any(|h| matches!(h.action, HitAction::Approve(_)))
        );
    }

    #[test]
    fn renders_pending_question_card_with_clickable_choices() {
        let scene = CompanionScene {
            mode: PlacementMode::Cursor,
            ask_question: Some(QuestionPrompt {
                question: "Which modern song or artist would you like me to play?".into(),
                choices: vec!["Daft Punk".into(), "Tame Impala".into()],
            }),
            ask_bar_open: true,
            ask_bar_draft: "Daft Punk".into(),
            ask_bar_pos: [480.0, 560.0],
            ..CompanionScene::default()
        };
        let frame = render_scene(&scene, 1280, 720);
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::AskQuestion)
        );
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::AskChoice(0))
        );
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::AskChoice(1))
        );
        assert!(frame.rgba.iter().any(|&b| b != 0));

        let choice_hit = frame
            .hits
            .iter()
            .rev()
            .find(|h| h.action == HitAction::AskChoice(1))
            .expect("choice hit");
        assert!(choice_hit.rect.y > 16.0);
    }

    #[test]
    fn renders_notch_capsule_and_ask_bar() {
        let scene = CompanionScene {
            mode: PlacementMode::Notch,
            mood: Mood::Thinking,
            status_tag: Some("Searching...".into()),
            ask_bar_open: true,
            ask_bar_draft: "What is Rust?".into(),
            ask_bar_pos: [300.0, 200.0],
            ..CompanionScene::default()
        };
        let frame = render_scene(&scene, 1280, 720);
        assert!(frame.hits.iter().any(|h| h.action == HitAction::Notch));
        assert!(frame.hits.iter().any(|h| h.action == HitAction::AskBar));
    }

    #[test]
    fn renders_sidebar_hologram_and_close_overlay_card() {
        let sidebar_scene = CompanionScene {
            mode: PlacementMode::Sidebar,
            form: BodyForm::Hologram,
            speech_text: "Sidebar ready".into(),
            map_card: Some((
                "Map".into(),
                vec![MapHighlight {
                    name: "India".into(),
                    label: None,
                    tone: [45, 212, 191],
                }],
            )),
            ..CompanionScene::default()
        };
        let frame = render_scene(&sidebar_scene, 1280, 720);
        assert!(frame.hits.iter().any(|h| h.action == HitAction::Orb));
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::CloseOverlayCard)
        );

        let holo_scene = CompanionScene {
            mode: PlacementMode::Docked,
            form: BodyForm::Hologram,
            ..CompanionScene::default()
        };
        let holo_frame = render_scene(&holo_scene, 640, 480);
        assert!(holo_frame.rgba.iter().any(|&b| b != 0));
    }

    #[test]
    fn renders_both_mode_notch_orb_and_clamped_notch() {
        let scene = CompanionScene {
            mode: PlacementMode::Both,
            mood: Mood::Speaking,
            speech_text: "Both surfaces live".into(),
            research_title: Some("SUMMARY".into()),
            research_items: vec!["Point".into()],
            // Off-screen position should be clamped inside the output.
            notch_pos: Some([-200.0, -100.0]),
            ..CompanionScene::default()
        };
        let frame = render_scene(&scene, 1280, 720);
        assert!(frame.hits.iter().any(|h| h.action == HitAction::Orb));
        assert!(frame.hits.iter().any(|h| h.action == HitAction::CloseCard));
        let notch = frame
            .hits
            .iter()
            .find(|h| h.action == HitAction::Notch)
            .expect("notch hit in Both mode");
        assert!(notch.rect.x >= 8.0, "notch x clamped: {}", notch.rect.x);
        assert!(notch.rect.y >= 8.0, "notch y clamped: {}", notch.rect.y);
        assert!(notch.rect.x + notch.rect.w <= 1280.0 - 8.0);
        assert!(notch.rect.y + notch.rect.h <= 720.0 - 8.0);
    }

    #[test]
    fn context_menu_shows_permission_row_with_cycle_command() {
        let scene = CompanionScene {
            mode: PlacementMode::Docked,
            menu_open: true,
            menu_pos: [100.0, 80.0],
            permission_label: "Accept edit".into(),
            ..CompanionScene::default()
        };
        let frame = render_scene(&scene, 1280, 720);
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::MenuItem(MenuCmd::CyclePermission))
        );
        // Other rows still present.
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == HitAction::MenuItem(MenuCmd::CycleMode))
        );
    }

    #[test]
    fn notch_position_moves_capsule_and_research_card() {
        let base = CompanionScene {
            mode: PlacementMode::Notch,
            status_tag: Some("Working".into()),
            research_title: Some("SUMMARY".into()),
            research_items: vec!["Point".into()],
            ..CompanionScene::default()
        };
        let moved = CompanionScene {
            notch_pos: Some([400.0, 300.0]),
            ..base.clone()
        };
        let a = render_scene(&base, 1280, 720);
        let b = render_scene(&moved, 1280, 720);
        let notch_a = a
            .hits
            .iter()
            .find(|h| h.action == HitAction::Notch)
            .unwrap();
        let notch_b = b
            .hits
            .iter()
            .find(|h| h.action == HitAction::Notch)
            .unwrap();
        assert_eq!(notch_a.rect.y, 10.0);
        assert!((notch_a.rect.x - (1280.0 - notch_a.rect.w) * 0.5).abs() < 0.01);
        assert_eq!((notch_b.rect.x, notch_b.rect.y), (400.0, 300.0));
        let card_a = a
            .hits
            .iter()
            .find(|h| h.action == HitAction::CloseCard)
            .unwrap();
        let card_b = b
            .hits
            .iter()
            .find(|h| h.action == HitAction::CloseCard)
            .unwrap();
        assert!(card_b.rect.y > card_a.rect.y);
    }
}
