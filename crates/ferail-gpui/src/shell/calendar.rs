//! The activity calendar: a year of days above the listing, tinted by how
//! many entries were last modified on each (docs/features/ACTIVITY_CALENDAR.md).
//!
//! Render reads the per-day counts the listing already holds and paints
//! them in one canvas. A click or a drag only rewrites the `mod:` term of
//! the tab's filter; the filter then does what it always does.

use std::cell::Cell;
use std::rc::Rc;

use ferail_core::activity_calendar::{self as model, Summary, WEEKS};
use gpui::{
    AnyElement, BorderStyle, Context, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, Point, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, bounds, div, point, px, quad, rems, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _};

use super::{Shell, TabId, ToggleActivityCalendar};

/// Sizes at `ui_scale == 1`, in pixels; the canvas multiplies them by the
/// rem size so the band zooms with the text.
const CELL: f32 = 11.0;
const PITCH: f32 = 14.0;
const LABELS: f32 = 16.0;
/// The most columns a very wide pane gets: about three years.
const MAX_WEEKS: i32 = 160;
const CELLS: usize = MAX_WEEKS as usize * 7;
/// Room each year arrow takes on the line of the month names.
const ARROW: f32 = 24.0;
/// A cell outside the window (after the last day).
const NO_DAY: u8 = u8::MAX;

/// Where the cells were painted last frame, so a mouse position can be
/// turned back into a day without any per-cell element.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandLayout {
    /// Left edge of the first column.
    x: f32,
    /// Top of the first row of cells, below the month labels.
    y: f32,
    /// Pixels per design pixel: the rem scale, or less when the pane is too
    /// narrow for a year of cells at that size.
    unit: f32,
    /// `unit` over the rem scale: 1 unless the cells had to shrink.
    shrink: f32,
    /// Columns painted this frame.
    weeks: i32,
    /// Columns the pane has room for: a year at least, more when it is
    /// wide. The next render paints that many.
    fit_weeks: i32,
}

impl BandLayout {
    /// Lay `weeks` columns out in a pane `width` wide, the last column
    /// against its right edge. Cells keep their size while the pane is wide
    /// enough, and shrink so that a whole year always stays in view.
    fn fit(x: f32, y: f32, width: f32, rem_unit: f32, weeks: i32) -> Self {
        let gap = PITCH - CELL;
        let fit_weeks = (((width / rem_unit + gap) / PITCH) as i32).clamp(WEEKS, MAX_WEEKS);
        let unit = rem_unit
            .min(width / (weeks as f32 * PITCH - gap))
            .max(0.1);
        let grid_width = (weeks as f32 * PITCH - gap) * unit;
        Self {
            x: x + (width - grid_width).max(0.0),
            y: y + LABELS * rem_unit,
            unit,
            shrink: unit / rem_unit,
            weeks,
            fit_weeks,
        }
    }

    fn pitch(&self) -> f32 {
        PITCH * self.unit
    }

    fn cell_origin(&self, week: i32, weekday: i32) -> (f32, f32) {
        (
            self.x + week as f32 * self.pitch(),
            self.y + weekday as f32 * self.pitch(),
        )
    }

    /// Column and row under a point, when it is over the grid.
    fn hit(&self, x: f32, y: f32) -> Option<(i32, i32)> {
        let week = ((x - self.x) / self.pitch()).floor() as i32;
        let row = ((y - self.y) / self.pitch()).floor() as i32;
        ((0..self.weeks).contains(&week) && (0..7).contains(&row)).then_some((week, row))
    }
}

/// Window-level state of the band. Nothing here is persisted but the
/// on/off switch, which lives in the app settings. A split window draws one
/// band per pane, so the pointer state names its tab.
#[derive(Default)]
pub struct CalendarUi {
    /// How many year steps back the window ends.
    years_back: u32,
    /// Day under the pointer, and the tab whose band it is in.
    hover: Option<(TabId, i32)>,
    /// A press in progress: its tab, the day it started on and the day it
    /// is over.
    drag: Option<(TabId, i32, i32)>,
}

/// Where a tab's band was last painted. Shared with its canvas.
pub type BandLayoutCell = Rc<Cell<Option<BandLayout>>>;

fn ordered((a, b): (i32, i32)) -> (i32, i32) {
    (a.min(b), a.max(b))
}

fn date_label(day: i32) -> String {
    let (year, month, day) = model::civil(day);
    tr!(
        "{month} {day}, {year}",
        month = ferail_core::month_short(month),
        day = day,
        year = year
    )
    .to_string()
}

impl Shell {
    pub(super) fn on_toggle_activity_calendar(
        &mut self,
        _: &ToggleActivityCalendar,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Toggle Activity Calendar");
        let on = !crate::feature_settings::activity_calendar();
        let existing = crate::app_state::load();
        crate::app_state::save(&crate::app_state::AppState {
            activity_calendar: Some(on),
            ..existing
        });
        self.calendar = CalendarUi::default();
        crate::boot::refresh_window_menu(cx);
        cx.notify();
    }

    /// The band shows for a folder listing and for Flat View; the other
    /// result surfaces have their own idea of what a row is.
    fn activity_calendar_applies(&self) -> bool {
        let tab = self.active_tab();
        crate::feature_settings::activity_calendar()
            && tab.platform_namespace.is_none()
            && tab.last_error.is_none()
            && tab
                .tool_result
                .as_ref()
                .is_none_or(|surface| surface.flat_mode().is_some())
    }

    fn calendar_day_at(
        &self,
        tab_id: TabId,
        position: Point<Pixels>,
        window: model::Window,
    ) -> Option<i32> {
        let tab = self.tabs.iter().find(|tab| tab.id == tab_id)?;
        let (week, weekday) = tab
            .calendar_layout
            .get()?
            .hit(f32::from(position.x), f32::from(position.y))?;
        window.day_at(week, weekday)
    }

    fn calendar_step(&mut self, older: bool, cx: &mut Context<Self>) {
        let years = &mut self.calendar.years_back;
        *years = if older {
            years.saturating_add(1)
        } else {
            years.saturating_sub(1)
        };
        self.calendar.hover = None;
        self.calendar.drag = None;
        cx.notify();
    }

    /// Write the chosen days into a tab's filter. Choosing the range the
    /// filter already holds removes it.
    fn calendar_choose(
        &mut self,
        tab_id: TabId,
        range: (i32, i32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = ordered(range);
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let text = &self.tabs[idx].filter_text;
        let chosen = (model::mod_range(text) != Some(range)).then_some(range);
        let text = model::with_mod_range(text, chosen);
        self.set_filter_text_in_tab(idx, text, window, cx);
    }

    /// Replace a tab's filter text from code and apply it the way an edit
    /// in the field would: in place for Flat View, by reloading the folder
    /// otherwise. Never escalates to a subtree search.
    pub(super) fn set_filter_text_in_tab(
        &mut self,
        idx: usize,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        let tab_id = tab.id;
        tab.filter_text.clone_from(&text);
        // A typed edit still waiting to launch its search is superseded.
        tab.filter_edit_epoch = tab.filter_edit_epoch.wrapping_add(1);
        tab.filter_suggestions.clear();
        let input = tab.filter_input.clone();
        let flat = tab
            .tool_result
            .as_ref()
            .is_some_and(|surface| surface.flat_mode().is_some());
        // `set_value` does not emit a change event, so both ends are set here.
        input.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        if flat {
            let table = self.tabs[idx].table.clone();
            table.update(cx, |state, cx| {
                state.delegate_mut().apply_flat_filter(&text);
                state.refresh(cx);
            });
            self.refresh_file_list_selection_in_tab(idx, cx);
        } else {
            let path = self.tabs[idx].current_dir.clone();
            self.load_path_for_tab(tab_id, path, cx);
        }
        cx.notify();
    }

    pub(super) fn activity_calendar_band(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.activity_calendar_applies() {
            return None;
        }
        let tab = self.active_tab();
        let tab_id = tab.id;
        let days = tab.table.read(cx).delegate().activity_days();
        let today = model::day_of(ferail_core::now_unix(), days.tz_offset_secs);
        // The last painted frame measured how many weeks the pane holds.
        let painted = tab.calendar_layout.get();
        let weeks = painted.map_or(WEEKS, |band| band.fit_weeks);
        let shrink = painted.map_or(1.0, |band| band.shrink);
        let window = model::Window::ending(today, self.calendar.years_back, weeks);
        let summary = Summary::new(&days.counts, window);
        let mut levels = [NO_DAY; CELLS];
        for week in 0..weeks {
            for weekday in 0..7 {
                if let Some(day) = window.day_at(week, weekday) {
                    levels[(week * 7 + weekday) as usize] = summary.level(days.counts.get(day));
                }
            }
        }
        let chosen = self
            .calendar
            .drag
            .filter(|(tab, ..)| *tab == tab_id)
            .map(|(_, from, to)| ordered((from, to)))
            .or_else(|| model::mod_range(&tab.filter_text));
        let hover = self
            .calendar
            .hover
            .filter(|(tab, day)| *tab == tab_id && window.contains(*day))
            .map(|(_, day)| day);
        // What the pointer is over, said in a tag painted beside the cell.
        let hover_tag: Option<(i32, SharedString)> = hover.map(|day| {
            let text = match days.counts.get(day) {
                0 => tr!("Nothing modified on {date}", date = date_label(day)).to_string(),
                count => trn!(
                    "{n} item modified on {date}",
                    "{n} items modified on {date}",
                    count,
                    date = date_label(day)
                )
                .to_string(),
            };
            (day, text.into())
        });
        let can_go_older = summary.older > 0;
        let can_go_newer = self.calendar.years_back > 0;

        let theme = cx.theme();
        let empty = theme.foreground.opacity(0.07);
        let tint = theme.success;
        let ring = theme.foreground;
        let label_color = theme.muted_foreground;
        let tag_background = theme.popover;
        let tag_border = theme.border;
        let layout = tab.calendar_layout.clone();
        let shell = cx.entity().downgrade();
        let grid = gpui::canvas(
            |_, _, _| {},
            move |area, _, win, cx| {
                let rem_unit = f32::from(win.rem_size()) / 16.0;
                let band = BandLayout::fit(
                    f32::from(area.origin.x),
                    f32::from(area.origin.y),
                    f32::from(area.size.width),
                    rem_unit,
                    weeks,
                );
                let unit = band.unit;
                // The number of columns and the band's height came from the
                // previous frame's layout. Painting cannot change them: ask
                // for a new render when the pane holds a different band.
                layout.set(Some(band));
                if band.fit_weeks != weeks || (band.shrink - shrink).abs() > 0.005 {
                    let shell = shell.clone();
                    cx.defer(move |cx| {
                        let _ = shell.update(cx, |_, cx| cx.notify());
                    });
                }
                let font = win.text_style().font();
                let font_size =
                    crate::text::tier_rems(crate::text::TextSize::Xxs).to_pixels(win.rem_size());
                let run = |text: &SharedString, color| gpui::TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let mut labelled_month = 0;
                let mut any_label = false;
                // The month names leave the two ends of their line to the
                // year arrows.
                let left = f32::from(area.origin.x);
                let right = left + f32::from(area.size.width);
                let mut label_free_x = left + ARROW * rem_unit;
                let label_limit = right - ARROW * rem_unit;
                for week in 0..weeks {
                    let (x, y) = band.cell_origin(week, 0);
                    // A month is named over the first column that starts in
                    // it, so a year that opens mid-month has no label there.
                    let (year, month, day_of_month) = model::civil(window.first + week * 7);
                    if month != labelled_month {
                        labelled_month = month;
                        if day_of_month <= 7 && x >= label_free_x {
                            // The year rides on the first label and on January.
                            let name = ferail_core::month_short(month);
                            let text: SharedString = if !any_label || month == 1 {
                                format!("{name} {year}").into()
                            } else {
                                name.into()
                            };
                            let line = win.text_system().shape_line(
                                text.clone(),
                                font_size,
                                &[run(&text, label_color)],
                                None,
                            );
                            let end = x + f32::from(line.width);
                            if end <= label_limit {
                                any_label = true;
                                label_free_x = end + 4.0 * rem_unit;
                                let _ = line.paint(
                                    point(px(x), area.origin.y),
                                    px(LABELS * rem_unit),
                                    gpui::TextAlign::Left,
                                    None,
                                    win,
                                    cx,
                                );
                            }
                        }
                    }
                    for weekday in 0..7 {
                        let level = levels[(week * 7 + weekday) as usize];
                        if level == NO_DAY {
                            continue;
                        }
                        let day = window.first + week * 7 + weekday;
                        let color = match level {
                            0 => empty,
                            level => tint.opacity(0.1 + 0.9 * f32::from(level) / 4.0),
                        };
                        let picked = chosen.is_some_and(|(lo, hi)| (lo..=hi).contains(&day));
                        let lit = picked || hover == Some(day);
                        win.paint_quad(quad(
                            bounds(
                                point(px(x), px(y + weekday as f32 * band.pitch())),
                                size(px(CELL * unit), px(CELL * unit)),
                            ),
                            px(2.5 * unit),
                            color,
                            px(if lit { 1.5 * unit } else { 0.0 }),
                            ring.opacity(if picked { 1.0 } else { 0.55 }),
                            BorderStyle::Solid,
                        ));
                    }
                }
                let Some((day, text)) = hover_tag else {
                    return;
                };
                let offset = day - window.first;
                let (cell_x, cell_y) = band.cell_origin(offset / 7, offset % 7);
                let tag_size =
                    crate::text::tier_rems(crate::text::TextSize::Xs).to_pixels(win.rem_size());
                let line = win.text_system().shape_line(
                    text.clone(),
                    tag_size,
                    &[run(&text, ring)],
                    None,
                );
                let pad = 6.0 * rem_unit;
                let height = 22.0 * rem_unit;
                let width = f32::from(line.width) + 2.0 * pad;
                // Right of the cell, or left of it near the edge.
                let after = cell_x + CELL * unit + pad;
                let tag_x = if after + width <= right {
                    after
                } else {
                    (cell_x - pad - width).max(left)
                };
                let bottom = f32::from(area.origin.y) + f32::from(area.size.height);
                let tag_y = (cell_y + (CELL * unit - height) / 2.0)
                    .min(bottom - height)
                    .max(f32::from(area.origin.y));
                win.paint_quad(quad(
                    bounds(point(px(tag_x), px(tag_y)), size(px(width), px(height))),
                    px(5.0 * rem_unit),
                    tag_background,
                    px(1.0),
                    tag_border,
                    BorderStyle::Solid,
                ));
                let _ = line.paint(
                    point(px(tag_x + pad), px(tag_y)),
                    px(height),
                    gpui::TextAlign::Left,
                    None,
                    win,
                    cx,
                );
            },
        )
        .size_full();

        let year_arrow = |older: bool, enabled: bool, cx: &Context<Self>| {
            Button::new((if older { "calendar-older" } else { "calendar-newer" }, tab_id.0))
                .xsmall()
                .ghost()
                .icon(if older {
                    IconName::ChevronLeft
                } else {
                    IconName::ChevronRight
                })
                .disabled(!enabled)
                .tooltip(if older {
                    tr!("Previous year")
                } else {
                    tr!("Next year")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.calendar_step(older, cx)))
        };

        let grid_area = div()
            .id(("activity-calendar-grid", tab_id.0))
            .w_full()
            // Shrunk cells need less height; the last frame's layout says
            // how much, and the canvas asks for a render when it is wrong.
            .h(rems(
                (LABELS + (7.0 * PITCH - (PITCH - CELL)) * shrink) / 16.0,
            ))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if let Some(day) = this.calendar_day_at(tab_id, event.position, window) {
                        this.calendar.drag = Some((tab_id, day, day));
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, _, cx| {
                let day = this.calendar_day_at(tab_id, event.position, window);
                let hover = day.map(|day| (tab_id, day));
                let mut changed = this.calendar.hover != hover;
                this.calendar.hover = hover;
                if event.pressed_button == Some(MouseButton::Left) {
                    if let (Some((tab, _, over)), Some(day)) = (&mut this.calendar.drag, day)
                        && *tab == tab_id
                        && *over != day
                    {
                        *over = day;
                        changed = true;
                    }
                } else if this.calendar.drag.take().is_some() {
                    // The button was released somewhere else.
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if let Some((tab, from, to)) = this.calendar.drag.take() {
                        this.calendar_choose(tab, (from, to), window, cx);
                    }
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if !*hovered
                    && this.calendar.hover.is_some_and(|(tab, _)| tab == tab_id)
                {
                    this.calendar.hover = None;
                    cx.notify();
                }
            }))
            .child(grid);

        // The grid runs the full width of the pane. The arrows sit over the
        // two ends of the line of month names.
        Some(
            div()
                .relative()
                .flex_none()
                .w_full()
                .py(rems(0.375))
                .border_b_1()
                .border_color(theme.border)
                .child(grid_area)
                .child(
                    div()
                        .absolute()
                        .top(rems(0.25))
                        .left_0()
                        .child(year_arrow(true, can_go_older, cx)),
                )
                .child(
                    div()
                        .absolute()
                        .top(rems(0.25))
                        .right_0()
                        .child(year_arrow(false, can_go_newer, cx)),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YEAR: f32 = WEEKS as f32 * PITCH - (PITCH - CELL);

    #[test]
    fn a_point_maps_back_to_its_cell() {
        let band = BandLayout::fit(100.0, 50.0, YEAR, 1.0, WEEKS);
        assert_eq!((band.unit, band.fit_weeks), (1.0, WEEKS));
        let (x, y) = band.cell_origin(10, 3);
        assert_eq!(band.hit(x + 1.0, y + 1.0), Some((10, 3)));
        assert_eq!(band.hit(99.0, y), None);
        assert_eq!(band.hit(x, 50.0), None, "the month labels are not days");
        assert_eq!(band.hit(x, y + 7.0 * PITCH), None);
        assert_eq!(band.hit(100.0 + 53.0 * PITCH, y), None);
    }

    #[test]
    fn a_narrow_pane_shrinks_the_cells_and_keeps_the_year() {
        let band = BandLayout::fit(0.0, 0.0, YEAR, 2.0, WEEKS);
        assert_eq!(band.unit, 1.0, "half the room at 2x means half-size cells");
        assert_eq!(band.fit_weeks, WEEKS);
        let (x, y) = band.cell_origin(WEEKS - 1, 6);
        assert!(x + CELL <= YEAR + 0.01);
        assert_eq!(band.hit(x, y), Some((WEEKS - 1, 6)));
        assert_eq!(band.hit(0.0, y), Some((0, 6)));
    }

    #[test]
    fn a_wide_pane_shows_more_weeks_up_to_its_right_edge() {
        // Room for 80 columns and a little more.
        let width = 80.0 * PITCH + 5.0;
        let stale = BandLayout::fit(0.0, 0.0, width, 1.0, WEEKS);
        assert_eq!(stale.fit_weeks, 80, "the next render paints 80 columns");
        let band = BandLayout::fit(0.0, 0.0, width, 1.0, 80);
        assert_eq!((band.unit, band.fit_weeks), (1.0, 80));
        let (x, y) = band.cell_origin(79, 0);
        assert!((x + CELL - width).abs() < 0.01, "today is against the edge");
        assert_eq!(band.hit(x, y), Some((79, 0)));
        assert_eq!(band.hit(0.0, y), None, "the spare room is on the left");
        let huge = BandLayout::fit(0.0, 0.0, 100_000.0, 1.0, MAX_WEEKS);
        assert_eq!(huge.fit_weeks, MAX_WEEKS);
    }
}
