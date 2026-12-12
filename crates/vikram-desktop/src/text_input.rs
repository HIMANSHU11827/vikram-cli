use std::borrow::Cow;
use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    InspectorElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PaintQuad, Pixels, Point, SharedString, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, actions, blue, div, fill, point, px, rgba, size,
};

actions!(
    ime_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
    ]
);

fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn prev_boundary(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text[..offset]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn next_boundary(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text[offset..]
        .char_indices()
        .nth(1)
        .map(|(index, _)| offset + index)
        .unwrap_or(text.len())
}

fn line_start(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text[..offset].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index)
}

fn offset_from_utf16(text: &str, offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in text.chars() {
        if utf16_count >= offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }
    utf8_offset
}

/// Truncate a placeholder to fit `max_width` with an ellipsis (single line).
fn fit_placeholder(
    window: &mut Window,
    text: &str,
    font_size: gpui::Pixels,
    font: gpui::Font,
    max_width: Option<gpui::Pixels>,
) -> String {
    let Some(max_width) = max_width else {
        return text.to_owned();
    };
    let fits = |candidate: &str| {
        let runs = [TextRun {
            len: candidate.len(),
            font: font.clone(),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
        window
            .text_system()
            .shape_line(candidate.into(), font_size, &runs, None)
            .width
            <= max_width
    };
    if fits(text) {
        return text.to_owned();
    }
    let mut prefix: String = text.chars().take(0).collect();
    for ch in text.chars() {
        let candidate = format!("{prefix}{ch}…");
        if !fits(&candidate) {
            break;
        }
        prefix.push(ch);
    }
    if prefix.is_empty() {
        "…".to_owned()
    } else {
        format!("{prefix}…")
    }
}

fn offset_to_utf16(text: &str, offset: usize) -> usize {
    let mut utf16_offset = 0;
    let mut utf8_count = 0;
    for ch in text.chars() {
        if utf8_count >= offset {
            break;
        }
        utf8_count += ch.len_utf8();
        utf16_offset += ch.len_utf16();
    }
    utf16_offset
}

fn range_to_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    let (start, end) = sorted_bounds(range);
    offset_to_utf16(text, clamp_offset(text, start))..offset_to_utf16(text, clamp_offset(text, end))
}

fn range_from_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    let (start, end) = sorted_bounds(range);
    offset_from_utf16(text, start)..offset_from_utf16(text, end)
}

fn sorted_bounds(range: &Range<usize>) -> (usize, usize) {
    (range.start.min(range.end), range.start.max(range.end))
}

fn clamp_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let (start, end) = sorted_bounds(range);
    clamp_offset(text, start)..clamp_offset(text, end)
}

fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

struct VisualRow {
    line_index: usize,
    top: Pixels,
    global_start: usize,
    global_end: usize,
    local_start: usize,
    local_end: usize,
}

struct LastLayout {
    text: String,
    lines: Vec<WrappedLine>,
    line_starts: Vec<usize>,
    line_tops: Vec<Pixels>,
    line_height: Pixels,
}

impl LastLayout {
    fn new(text: String, lines: Vec<WrappedLine>, line_height: Pixels) -> Self {
        let mut line_starts = Vec::with_capacity(lines.len());
        let mut line_tops = Vec::with_capacity(lines.len());
        let mut start = 0;
        let mut top = px(0.0);
        for line in &lines {
            line_starts.push(start);
            line_tops.push(top);
            start += line.len() + 1;
            top += line.size(line_height).height;
        }
        Self {
            text,
            lines,
            line_starts,
            line_tops,
            line_height,
        }
    }

    fn rows(&self) -> Vec<VisualRow> {
        let mut rows = Vec::new();
        for (line_index, line) in self.lines.iter().enumerate() {
            let line_start = self.line_starts[line_index];
            let mut local_ends: Vec<usize> = line
                .wrap_boundaries
                .iter()
                .map(|boundary| {
                    line.runs()
                        .get(boundary.run_ix)
                        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
                        .map_or(line.len(), |glyph| glyph.index)
                })
                .collect();
            local_ends.push(line.len());
            let mut local_start = 0;
            for (row_index, local_end) in local_ends.into_iter().enumerate() {
                let local_end = local_end.clamp(local_start, line.len());
                rows.push(VisualRow {
                    line_index,
                    top: self.line_tops[line_index] + self.line_height * row_index,
                    global_start: line_start + local_start,
                    global_end: line_start + local_end,
                    local_start,
                    local_end,
                });
                local_start = local_end;
            }
        }
        rows
    }

    fn position_for_index(&self, index: usize) -> Option<Point<Pixels>> {
        if self.lines.is_empty() {
            return None;
        }
        let index = clamp_offset(&self.text, index);
        let rows = self.rows();
        let row = rows
            .iter()
            .find(|row| row.global_start == index)
            .or_else(|| {
                rows.iter()
                    .find(|row| index > row.global_start && index <= row.global_end)
            })
            .or_else(|| rows.last())?;
        let line = &self.lines[row.line_index];
        let line_start = self.line_starts[row.line_index];
        let row_x = line.unwrapped_layout.x_for_index(row.local_start);
        let x = line.unwrapped_layout.x_for_index(index - line_start) - row_x;
        Some(point(x, row.top))
    }

    fn index_for_point(&self, point: Point<Pixels>) -> usize {
        let rows = self.rows();
        let row = rows
            .iter()
            .find(|row| point.y >= row.top && point.y < row.top + self.line_height)
            .or_else(|| {
                if point.y < px(0.0) {
                    rows.first()
                } else {
                    rows.last()
                }
            });
        let Some(row) = row else {
            return 0;
        };
        let line = &self.lines[row.line_index];
        let line_start = self.line_starts[row.line_index];
        let x = point.x + line.unwrapped_layout.x_for_index(row.local_start);
        let local = line
            .unwrapped_layout
            .closest_index_for_x(x)
            .clamp(row.local_start, row.local_end);
        line_start + local
    }

    fn segments_for_range(&self, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
        let range = clamp_range(&self.text, range);
        let mut segments = Vec::new();
        for row in self.rows() {
            let start = range.start.max(row.global_start);
            let end = range.end.min(row.global_end);
            if start >= end {
                continue;
            }
            let line = &self.lines[row.line_index];
            let line_start = self.line_starts[row.line_index];
            let row_x = line.unwrapped_layout.x_for_index(row.local_start);
            let x1 = line.unwrapped_layout.x_for_index(start - line_start) - row_x;
            let x2 = line.unwrapped_layout.x_for_index(end - line_start) - row_x;
            let (left, right) = if x1 <= x2 { (x1, x2) } else { (x2, x1) };
            segments.push(Bounds::new(
                point(left, row.top),
                size(right - left, self.line_height),
            ));
        }
        segments
    }
}

pub struct ImeInput {
    focus_handle: FocusHandle,
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    placeholder: String,
    last_layout: Option<LastLayout>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

#[allow(dead_code)]
impl ImeInput {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            placeholder: String::new(),
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn set_text(&mut self, cx: &mut Context<Self>, text: String) {
        self.content = normalize_newlines(&text).into_owned();
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout = None;
        self.last_bounds = None;
        self.is_selecting = false;
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_text(cx, String::new());
    }

    /// Insert a newline at the cursor (for Shift+Enter wiring by the owner).
    pub fn insert_newline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, "\n", window, cx);
    }

    pub fn set_placeholder(&mut self, cx: &mut Context<Self>, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx);
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let start = line_start(&self.content, self.cursor_offset());
        self.move_to(start, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let end = line_end(&self.content, self.cursor_offset());
        self.move_to(end, window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let range = clamp_range(&self.content, &self.selected_range);
        if !range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[range].to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let range = clamp_range(&self.content, &self.selected_range);
        if !range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[range].to_string()));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = clamp_offset(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(layout)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if layout.text != self.content {
            return 0;
        }
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        layout.index_for_point(point(position.x - bounds.left(), position.y - bounds.top()))
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = clamp_offset(&self.content, offset);
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        prev_boundary(&self.content, offset)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        next_boundary(&self.content, offset)
    }

    fn target_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        let range = range_utf16
            .as_ref()
            .map(|range| range_from_utf16(&self.content, range))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        clamp_range(&self.content, &range)
    }

    fn splice_content(&mut self, range: Range<usize>, new_text: &str) -> Range<usize> {
        let mut content =
            String::with_capacity(self.content.len() - (range.end - range.start) + new_text.len());
        content.push_str(&self.content[..range.start]);
        content.push_str(new_text);
        content.push_str(&self.content[range.end..]);
        self.content = content;
        range.start..range.start + new_text.len()
    }
}

impl EntityInputHandler for ImeInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = clamp_range(
            &self.content,
            &range_from_utf16(&self.content, &range_utf16),
        );
        actual_range.replace(range_to_utf16(&self.content, &range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = clamp_range(&self.content, &self.selected_range);
        Some(UTF16Selection {
            range: range_to_utf16(&self.content, &range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = clamp_range(
            &self.content,
            &range_from_utf16(&self.content, &range_utf16),
        );
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| range_to_utf16(&self.content, range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.target_range(range_utf16);
        let new_text = normalize_newlines(new_text);
        let inserted = self.splice_content(range, &new_text);
        self.selected_range = inserted.end..inserted.end;
        self.selection_reversed = false;
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.target_range(range_utf16);
        let new_text = normalize_newlines(new_text);
        let inserted = self.splice_content(range, &new_text);
        self.marked_range = (!new_text.is_empty()).then_some(inserted.clone());
        let selected = new_selected_range_utf16
            .map(|selected| {
                let insertion_start_utf16 = offset_to_utf16(&self.content, inserted.start);
                let inserted_length_utf16 = new_text.encode_utf16().count();
                let start_utf16 = insertion_start_utf16 + selected.start.min(inserted_length_utf16);
                let end_utf16 = insertion_start_utf16 + selected.end.min(inserted_length_utf16);
                range_from_utf16(&self.content, &(start_utf16..end_utf16))
            })
            .unwrap_or_else(|| inserted.end..inserted.end);
        self.selected_range = clamp_range(&self.content, &selected);
        self.selection_reversed = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        if layout.text != self.content {
            return None;
        }
        let range = range_from_utf16(&self.content, &range_utf16);
        let segments = layout.segments_for_range(&range);
        if segments.is_empty() {
            let position = layout.position_for_index(range.start)?;
            return Some(Bounds::new(
                bounds.origin + position,
                size(px(0.0), layout.line_height),
            ));
        }
        let mut left = segments[0].origin.x;
        let mut top = segments[0].origin.y;
        let mut right = segments[0].origin.x + segments[0].size.width;
        let mut bottom = segments[0].origin.y + segments[0].size.height;
        for segment in &segments[1..] {
            left = left.min(segment.origin.x);
            top = top.min(segment.origin.y);
            right = right.max(segment.origin.x + segment.size.width);
            bottom = bottom.max(segment.origin.y + segment.size.height);
        }
        Some(Bounds::from_corners(
            point(bounds.left() + left, bounds.top() + top),
            point(bounds.left() + right, bounds.top() + bottom),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let Some(layout) = self.last_layout.as_ref() else {
            return Vec::new();
        };
        if layout.text != self.content {
            return Vec::new();
        }
        let range = range_from_utf16(&self.content, &range_utf16);
        layout
            .segments_for_range(&range)
            .into_iter()
            .map(|segment| Bounds::new(bounds.origin + segment.origin, segment.size))
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        if layout.text != self.content {
            return None;
        }
        let local = self.last_bounds.as_ref()?.localize(&point)?;
        Some(offset_to_utf16(
            &self.content,
            layout.index_for_point(local),
        ))
    }
}

struct TextElement {
    input: Entity<ImeInput>,
}

struct PrepaintState {
    layout: Option<LastLayout>,
    selection: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let display_text: SharedString = if input.content.is_empty() {
            input.placeholder.clone().into()
        } else {
            input.content.clone().into()
        };
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let font = style.font();
        let color = style.color;
        let placeholder = if input.content.is_empty() {
            Some(input.placeholder.clone())
        } else {
            None
        };
        let layout_id = window.request_measured_layout(
            Style::default(),
            move |known_dimensions, available_space, window, _cx| {
                let wrap_width = known_dimensions.width.or(match available_space.width {
                    AvailableSpace::Definite(width) => Some(width),
                    AvailableSpace::MinContent | AvailableSpace::MaxContent => None,
                });
                let display_text: SharedString = match &placeholder {
                    Some(text) => {
                        fit_placeholder(window, text, font_size, font.clone(), wrap_width).into()
                    }
                    None => display_text.clone(),
                };
                let runs = vec![TextRun {
                    len: display_text.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }];
                let mut width = px(0.0);
                let mut height = px(0.0);
                if let Ok(lines) = window.text_system().shape_text(
                    display_text.clone(),
                    font_size,
                    &runs,
                    wrap_width,
                    None,
                ) {
                    for line in &lines {
                        let line_size = line.size(line_height);
                        height += line_size.height;
                        width = width.max(line_size.width);
                    }
                }
                if height == px(0.0) {
                    height = line_height;
                }
                size(
                    known_dimensions
                        .width
                        .unwrap_or_else(|| wrap_width.unwrap_or(width)),
                    height,
                )
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = clamp_range(&content, &input.selected_range);
        let marked_range = if content.is_empty() {
            None
        } else {
            input
                .marked_range
                .as_ref()
                .map(|range| clamp_range(&content, range))
        };
        let cursor = clamp_offset(&content, input.cursor_offset());
        let style = window.text_style();
        let line_height = window.line_height();

        let (display_text, text_color) = if content.is_empty() {
            (
                fit_placeholder(
                    window,
                    &input.placeholder,
                    style.font_size.to_pixels(window.rem_size()),
                    style.font(),
                    (bounds.size.width > px(0.0)).then_some(bounds.size.width),
                ),
                gpui::Hsla {
                    a: style.color.a * 0.45,
                    ..style.color
                },
            )
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match marked_range {
            Some(marked_range) if !marked_range.is_empty() => vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect::<Vec<_>>(),
            _ => vec![run],
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let wrap_width = (bounds.size.width > px(0.0)).then_some(bounds.size.width);
        let lines: Vec<WrappedLine> = window
            .text_system()
            .shape_text(
                display_text.clone().into(),
                font_size,
                &runs,
                wrap_width,
                None,
            )
            .map(|lines| lines.into_iter().collect())
            .unwrap_or_default();
        let layout = LastLayout::new(display_text, lines, line_height);

        let selection: Vec<PaintQuad> = if selected_range.is_empty() {
            Vec::new()
        } else {
            layout
                .segments_for_range(&selected_range)
                .into_iter()
                .map(|segment| {
                    fill(
                        Bounds::new(bounds.origin + segment.origin, segment.size),
                        rgba(0x3311ff30),
                    )
                })
                .collect()
        };
        let cursor = if selected_range.is_empty() {
            let position = layout
                .position_for_index(cursor)
                .unwrap_or(point(px(0.0), px(0.0)));
            Some(fill(
                Bounds::new(bounds.origin + position, size(px(2.0), line_height)),
                blue(),
            ))
        } else {
            None
        };

        PrepaintState {
            layout: Some(layout),
            selection,
            cursor,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for quad in std::mem::take(&mut prepaint.selection) {
            window.paint_quad(quad);
        }
        if let Some(layout) = prepaint.layout.as_ref() {
            for (index, line) in layout.lines.iter().enumerate() {
                let origin = point(bounds.left(), bounds.top() + layout.line_tops[index]);
                line.paint(
                    origin,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .unwrap();
            }
        }
        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
        if let Some(layout) = prepaint.layout.take() {
            self.input.update(cx, |input, _cx| {
                input.last_layout = Some(layout);
                input.last_bounds = Some(bounds);
            });
        }
    }
}

impl Render for ImeInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("ImeInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for ImeInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets() {
        let text = "e🙂漢";
        assert_eq!(offset_to_utf16(text, 0), 0);
        assert_eq!(offset_to_utf16(text, 1), 1);
        assert_eq!(offset_to_utf16(text, 5), 3);
        assert_eq!(offset_to_utf16(text, 8), 4);
        assert_eq!(offset_to_utf16(text, 99), 4);
        assert_eq!(offset_from_utf16(text, 0), 0);
        assert_eq!(offset_from_utf16(text, 1), 1);
        assert_eq!(offset_from_utf16(text, 3), 5);
        assert_eq!(offset_from_utf16(text, 4), 8);
        assert_eq!(offset_from_utf16(text, 99), 8);
        // Mid-surrogate offset rounds up to the next char boundary (GPUI example semantics).
        assert_eq!(offset_from_utf16(text, 2), 5);
    }

    #[test]
    fn utf16_ranges() {
        let text = "e🙂漢";
        assert_eq!(range_to_utf16(text, &(1..5)), 1..3);
        assert_eq!(range_from_utf16(text, &(1..3)), 1..5);
        assert_eq!(range_from_utf16(text, &(3..99)), 5..8);
        let reversed = Range { start: 2, end: 1 };
        assert_eq!(range_from_utf16("abc", &reversed), 1..2);
        assert_eq!(range_to_utf16("", &(0..0)), 0..0);
        assert_eq!(offset_from_utf16("", 3), 0);
        assert_eq!(offset_to_utf16("", 3), 0);
    }

    #[test]
    fn boundaries_and_lines() {
        let text = "héllo\n🙂x";
        assert_eq!(prev_boundary(text, 3), 1);
        assert_eq!(next_boundary(text, 3), 4);
        assert_eq!(prev_boundary("ab\ncd", 3), 2);
        assert_eq!(next_boundary("ab\ncd", 2), 3);
        assert_eq!(prev_boundary("ab\ncd", 0), 0);
        assert_eq!(next_boundary("ab\ncd", 5), 5);
        assert_eq!(line_start("ab\ncd\nef", 4), 3);
        assert_eq!(line_end("ab\ncd\nef", 4), 5);
        assert_eq!(line_start("ab\ncd\nef", 2), 0);
        assert_eq!(line_end("ab\ncd\nef", 2), 2);
        assert_eq!(line_start("ab\ncd\nef", 8), 6);
        assert_eq!(line_end("ab\ncd\nef", 6), 8);
    }

    #[test]
    fn clamp_and_normalize() {
        assert_eq!(clamp_offset("héllo", 2), 1);
        assert_eq!(clamp_offset("héllo", 99), 6);
        assert_eq!(clamp_range("héllo", &(2..99)), 1..6);
        let reversed = Range { start: 4, end: 1 };
        assert_eq!(clamp_range("héllo", &reversed), 1..4);
        assert_eq!(normalize_newlines("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(normalize_newlines("a\nb"), "a\nb");
    }
}
