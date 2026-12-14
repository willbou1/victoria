pub mod histogram;
pub mod state;
pub mod theme;

use state::*;
use theme::{TableTheme, Theme};

fn visible_width(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut width = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            width += 1;
            i += ch.len_utf8();
        }
    }
    width
}

pub enum Alignment {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub enum Sort {
    None,
    Increasing,
    Decreasing,
}

impl Default for Sort {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Clone, Copy)]
enum Junction {
    Top,
    Center,
    Bottom,
    SubTop,
    SubBottom,
    SubTotal,
    SubLast,
}

pub struct Column<R: Row> {
    pub header: &'static str,
    pub alignment: Alignment,
    pub max_width: Option<usize>,
    pub flex: Option<usize>,
    pub total: Option<fn(&[&R]) -> String>,
    pub value: fn(&R, width: Option<usize>) -> String,
    pub theme: Option<fn(&R) -> Option<R::Theme>>,
}

pub struct TextSubSection<R: Row> {
    pub header: &'static str,
    pub key: char,
    pub content: fn(&R, width: usize) -> String,
}

pub struct TableSubSection<R, S>
where
    R: Row,
    S: Row<SectionKey = R::SectionKey, Theme = R::Theme> + 'static,
{
    pub section_key: R::SectionKey,
    pub header: &'static str,
    pub key: char,
    pub content: fn(&R, width: usize) -> Option<(Table<S>, Vec<&S>)>,
}

pub trait SubSection<R>
where
    R: Row,
{
    fn header(&self) -> &'static str;
    fn key(&self) -> char;
    fn content(
        &self,
        row: &R,
        state: Option<&mut TableState<R::SectionKey>>,
        width: usize,
    ) -> String;
    fn section_key(&self) -> Option<R::SectionKey>;
    fn new_state(&self) -> Option<TableState<R::SectionKey>>;
}

impl<R> SubSection<R> for TextSubSection<R>
where
    R: Row,
{
    fn header(&self) -> &'static str {
        self.header
    }

    fn key(&self) -> char {
        self.key
    }

    fn content(
        &self,
        row: &R,
        _state: Option<&mut TableState<R::SectionKey>>,
        width: usize,
    ) -> String {
        (self.content)(row, width)
    }

    fn section_key(&self) -> Option<R::SectionKey> {
        None
    }

    fn new_state(&self) -> Option<TableState<R::SectionKey>> {
        None
    }
}

impl<R, S> SubSection<R> for TableSubSection<R, S>
where
    R: Row,
    S: Row<SectionKey = R::SectionKey, Theme = R::Theme>,
{
    fn header(&self) -> &'static str {
        self.header
    }

    fn key(&self) -> char {
        self.key
    }

    fn content(
        &self,
        row: &R,
        state: Option<&mut TableState<R::SectionKey>>,
        width: usize,
    ) -> String {
        (self.content)(row, width)
            .map(|(mut table, rows)| table.render(rows, state.unwrap(), width).to_string())
            .unwrap_or_default()
    }

    fn section_key(&self) -> Option<R::SectionKey> {
        Some(self.section_key)
    }

    fn new_state(&self) -> Option<TableState<R::SectionKey>> {
        Some(TableState::new::<S>(false))
    }
}

impl<R: Row> Column<R> {
    pub const DEFAULT: Self = Self {
        header: "",
        alignment: Alignment::Left,
        max_width: None,
        flex: None,
        total: None,
        theme: None,
        value: |_, _| String::new(),
    };
}

pub type RowHash = u64;
pub trait Row {
    type SectionKey: Copy;
    type Theme: TableTheme;

    fn id(&self) -> RowHash;
    fn revision(&self) -> Option<usize> {
        None
    }

    fn columns() -> &'static [Column<Self>]
    where
        Self: Sized,
    {
        &[]
    }

    fn sub_sections() -> &'static [&'static dyn SubSection<Self>]
    where
        Self: Sized,
    {
        &[]
    }
}

pub struct Table<R>
where
    R: Row + 'static,
{
    columns: &'static [Column<R>],
    padding: usize,

    focused: bool,
    flex_total: usize,
    render: String,
    widths: Vec<usize>,
    row: usize,
    col: usize,
}

impl<R> Table<R>
where
    R: Row + 'static,
{
    pub fn new(padding: usize) -> Self {
        Self {
            focused: true,
            columns: R::columns(),
            padding,
            render: String::new(),
            widths: Vec::new(),
            flex_total: R::columns().iter().map(|c| c.flex.unwrap_or(0)).sum(),
            row: 0,
            col: 0,
        }
    }

    pub fn num_row(&self) -> usize {
        self.row
    }

    fn render_theme(&mut self, theme: R::Theme) {
        self.render.push_str(&theme.apply());
    }

    fn reset_theme(&mut self, theme: R::Theme) {
        self.render.push_str(&theme.cleanup());
    }

    fn render_newline(&mut self) {
        self.row += 1;
        self.render.push('\r');
        self.render.push('\n');
    }

    fn render_n(&mut self, c: char, width: usize) {
        self.render.extend(std::iter::repeat_n(c, width));
    }

    fn render_padding(&mut self) {
        self.render_n(' ', self.padding);
    }

    fn render_cell(&mut self, c: usize, cell: &str, theme: R::Theme) {
        use Alignment::*;
        let width = self.widths[c];
        let aligned_cell = match self.columns[c].alignment {
            Left => format!("{cell:<width$}"),
            Right => format!("{cell:>width$}"),
        };
        self.render_theme(theme);
        self.render.push_str(&aligned_cell);
        self.reset_theme(theme);
    }

    fn render_sub_sections(&mut self, state: &mut RowState<R::SectionKey>) -> usize {
        let start = self.render.len();
        let theme = if self.focused {
            R::Theme::SELECTED
        } else {
            R::Theme::NORMAL
        };
        self.render_theme(theme);
        self.render.push('┤');
        self.reset_theme(theme);
        self.render.push(' ');
        let mut col = self.col + self.padding + 2;
        for (s, section) in R::sub_sections().iter().enumerate() {
            let theme = if state.show_sections[s] {
                R::Theme::SELECTED
            } else {
                R::Theme::NORMAL
            };
            self.render_theme(theme);
            self.render.push('[');
            self.render.push(section.key());
            self.render.push(']');
            self.render.push(' ');
            self.render.push_str(section.header());
            self.render.push(' ');
            self.reset_theme(theme);
            let width = section.header().chars().count() + 4;
            state.place_section(s, col, self.row, width, 1);
            col += width + 1;
        }
        self.render_theme(theme);
        self.render.push('├');
        self.reset_theme(theme);
        visible_width(&self.render[start..self.render.len()])
    }

    fn junction_chars(junction: Junction) -> (char, char, char) {
        use Junction::*;
        match junction {
            Top => ('╭', '┬', '╮'),
            Center => ('├', '┼', '┤'),
            Bottom => ('╰', '┴', '╯'),
            SubTop => ('├', '┴', '┤'),
            SubBottom => ('├', '┬', '┤'),
            SubTotal => ('├', '┬', '┤'),
            SubLast => ('╰', '─', '╯'),
        }
    }

    fn render_h_sparator(
        &mut self,
        junction: Junction,
        state: Option<&mut RowState<R::SectionKey>>,
    ) {
        let (left, junction_char, right) = Self::junction_chars(junction);
        let theme = if self.focused {
            R::Theme::SELECTED
        } else {
            R::Theme::NORMAL
        };
        self.render_theme(theme);
        self.render.push(left);
        let mut sections_len = self.padding;
        self.render_n('─', self.padding);
        self.reset_theme(theme);
        if let Junction::SubTop = junction {
            sections_len += self.render_sub_sections(state.unwrap());
        }
        self.render_theme(theme);
        let mut end = 0;
        for (c, &width) in self.widths.clone().iter().enumerate() {
            end += self.padding * 2 + width;
            if end > sections_len {
                self.render_n('─', (end - sections_len).min(self.padding * 2 + width));
            }
            end += 1;
            if c + 1 < self.widths.len() && end > sections_len {
                self.render.push(junction_char);
            }
        }
        self.render.push(right);
        self.reset_theme(theme);
        self.render_newline();
    }

    fn render_v_separator(&mut self, marked: bool) {
        let theme = if marked && self.focused {
            R::Theme::MARKED
        } else if self.focused {
            R::Theme::SELECTED
        } else {
            R::Theme::NORMAL
        };
        self.render_theme(theme);
        self.render.push('│');
        self.reset_theme(theme);
    }

    fn render_sub(&mut self, width: usize, row: &R, state: &mut RowState<R::SectionKey>) {
        for (i, opened) in state.show_sections.iter().enumerate() {
            if !*opened {
                continue;
            }

            let sub = R::sub_sections()[i].content(
                row,
                state.sub_table_states[i].as_mut(),
                width - 2 * (self.padding + 1),
            );
            state.sub_table_states[i]
                .as_mut()
                .map(|s| s.position(self.col + self.padding, self.row));

            for line in sub.lines() {
                self.render_v_separator(state.marked);
                self.render_padding();
                self.render.push_str(line);
                self.render_n(' ', width - visible_width(line) - self.padding - 2);
                self.render_v_separator(state.marked);
                self.render_newline();
            }
        }
    }

    fn render_cells(&mut self, cells: &[String], themes: &[R::Theme], marked: bool) {
        self.render_v_separator(marked);
        for c in 0..self.columns.len() {
            self.render_padding();
            self.render_cell(c, &cells[c], themes[c]);
            self.render_padding();
            self.render_v_separator(marked);
        }
        self.render_newline();
    }

    fn chop_string(&self, width: usize, cell: &str) -> String {
        if cell.chars().count() > width {
            cell.chars().take(width - 1).chain(['…']).collect()
        } else {
            cell.to_string()
        }
    }

    fn show_total(state: &TableState<R::SectionKey>) -> bool {
        state.show_total && R::columns().iter().filter(|c| c.total.is_some()).count() > 0
    }

    pub fn render<'a, I>(
        &mut self,
        rows: I,
        state: &mut TableState<R::SectionKey>,
        width: usize,
    ) -> &str
    where
        I: IntoIterator<Item = &'a R>,
    {
        self.row = state.bounding_box.row;
        let first_row = self.row;
        self.col = state.bounding_box.col + 1;
        let rows: Vec<_> = rows.into_iter().collect();
        state.reconcile(rows.iter().map(|r| r.id()).collect());
        self.render.clear();
        self.focused = state.prev_focused.map_or(true, |pf| pf) && state.focused_section.is_none();

        let mut filled_columns: Vec<Vec<_>> = Vec::new();
        for col in self.columns {
            let mut filled_column = vec![col.header.to_string()];
            filled_column.extend(rows.iter().map(|r| {
                if col.flex.is_none() {
                    self.chop_string(col.max_width.unwrap_or(usize::MAX), &(col.value)(r, None))
                } else {
                    String::new()
                }
            }));
            if Self::show_total(state) {
                filled_column.push(col.total.map(|t| t(&rows)).unwrap_or(String::new()));
            }
            filled_columns.push(filled_column);
        }

        let natural_widths: Vec<usize> = filled_columns
            .iter()
            .map(|fc| {
                fc.iter()
                    .map(|cell| cell.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();

        let taken_width: usize = natural_widths
            .iter()
            .zip(self.columns.iter())
            .filter(|(_, col)| col.flex.is_none())
            .map(|(width, _)| *width)
            .sum();

        let separator_width = (2 * self.padding + 1) * self.columns.len() + 1;

        self.widths = natural_widths;

        let mut remaining = width.saturating_sub(taken_width + separator_width);
        let mut remaining_flex = self.flex_total;

        for (c, col) in self.columns.iter().enumerate() {
            if let Some(flex) = col.flex {
                let column_width =
                    ((remaining as u128 * flex as u128) / remaining_flex as u128) as usize;

                self.widths[c] = column_width;
                if col.flex.is_some() {
                    filled_columns[c][1..]
                        .iter_mut()
                        .zip(rows.iter())
                        .for_each(|(cell, row)| {
                            *cell = self.chop_string(
                                self.widths[c],
                                &(col.value)(row, Some(self.widths[c])),
                            );
                        });
                }
                remaining -= column_width;
                remaining_flex -= flex;
            }
        }
        let width = self.widths.iter().sum::<usize>() + separator_width;

        self.render_h_sparator(Junction::Top, None);
        self.render_cells(
            &self
                .columns
                .iter()
                .map(|c| c.header.to_string())
                .collect::<Vec<_>>(),
            &vec![R::Theme::HEADER; R::columns().len()],
            false,
        );
        self.render_h_sparator(Junction::Center, None);

        for (r, row) in rows.iter().enumerate() {
            let first_row = self.row;
            let row_state = state.row_states.get_mut(&row.id()).unwrap();
            let theme = if let Some(hash) = state.selected_row
                && hash == row.id()
                && self.focused
            {
                R::Theme::SELECTED
            } else {
                R::Theme::NORMAL
            };
            self.render_cells(
                &filled_columns
                    .iter()
                    .map(|c| c[r + 1].clone())
                    .collect::<Vec<_>>(),
                &R::columns()
                    .iter()
                    .map(|c| c.theme.and_then(|t| t(row)).unwrap_or(theme))
                    .collect::<Vec<_>>(),
                row_state.marked,
            );
            if row_state.show_sub {
                self.render_h_sparator(Junction::SubTop, Some(row_state));
                self.render_sub(width, row, row_state);
                if r != rows.len() - 1 {
                    self.render_h_sparator(Junction::SubBottom, None);
                }
            }
            row_state.place(self.col, first_row, width - 2, self.row - first_row);
        }

        let bottom_sub = rows.last().map_or(false, |row| {
            state
                .row_states
                .get(&row.id())
                .map_or(false, |r| r.show_sub)
        });

        if Self::show_total(state) {
            if bottom_sub {
                self.render_h_sparator(Junction::SubTotal, None);
            } else {
                self.render_h_sparator(Junction::Center, None);
            }
            self.render_cells(
                &filled_columns
                    .iter()
                    .map(|c| c[rows.len() + 1].clone())
                    .collect::<Vec<_>>(),
                &vec![R::Theme::TOTAL; R::columns().len()],
                false,
            );
            self.render_h_sparator(Junction::Bottom, None);
        } else if bottom_sub {
            self.render_h_sparator(Junction::SubLast, None);
        } else {
            self.render_h_sparator(Junction::Bottom, None);
        }

        state.scale(width, self.row - first_row - 1);
        &self.render
    }
}
