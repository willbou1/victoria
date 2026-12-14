use super::theme::{HistogramTheme, Theme};

pub trait Point {
    type Theme: HistogramTheme;

    fn value(&self) -> usize;
    fn shade(&self) -> f64;
    fn special(&self) -> bool {
        false
    }
}

pub struct Histogram {
    height: usize,
    max: Option<usize>,
}

impl Histogram {
    pub fn new(height: usize, max: Option<usize>) -> Self {
        Self { height, max }
    }

    pub fn render<'a, P, I>(&self, points: I, width: usize) -> String
    where
        P: Point + 'static,
        I: IntoIterator<Item = &'a P>,
    {
        const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let mut rendered = String::new();
        let points: Vec<_> = points.into_iter().collect();

        if points.len() == 0 {
            return rendered;
        }

        let mut groups: Vec<_> = points.chunks(1).collect();
        let mut chunk_size = 1;
        loop {
            let values: Vec<_> = groups
                .iter()
                .map(|g| {
                    g.iter()
                        .map(|p| p.value().min(self.max.unwrap_or(usize::MAX)))
                        .sum()
                })
                .collect();
            let max = values
                .iter()
                .copied()
                .max()
                .unwrap_or(0)
                .max(self.max.unwrap_or(0));
            let max_width = max.to_string().len();
            let scale_width = max_width + 3;
            let plot_width = width.saturating_sub(scale_width);

            if plot_width < values.len() {
                if chunk_size == 1 {
                    chunk_size = points.len().div_ceil(plot_width);
                } else {
                    chunk_size += 1;
                }
                groups = points.chunks(chunk_size).collect();
                continue;
            }

            let shades: Vec<_> = groups
                .iter()
                .map(|g| g.iter().map(|p| p.shade()).sum::<f64>() / chunk_size as f64)
                .collect();
            let specials: Vec<_> = groups
                .iter()
                .map(|g| g.iter().any(|p| p.special()))
                .collect();
            let bar_width = plot_width / values.len();
            let taken = bar_width * values.len();
            let remaining = plot_width - taken;

            let num_div = self.height * 8;

            for l in 0..self.height {
                if l == 0 {
                    rendered.push_str(&format!("{max:>max_width$} ┤ "));
                } else if l == self.height - 1 {
                    rendered.push_str(&format!("{:>max_width$} ┤ ", 0));
                } else {
                    rendered.push_str(&format!("{:>max_width$} │ ", ""));
                }

                let d_lower = (self.height - 1 - l) * 8;

                for ((value, shade), special) in
                    values.iter().zip(shades.iter()).zip(specials.iter())
                {
                    let d = (num_div * value).checked_div(max).unwrap_or(0);
                    let d_sub = (d as i32 - d_lower as i32).clamp(0, 8);
                    let block = BLOCKS[d_sub as usize];
                    let theme = if *special {
                        P::Theme::SPECIAL
                    } else {
                        P::Theme::shade(*shade)
                    };
                    rendered.push_str(&P::Theme::apply(&theme));
                    rendered.extend(std::iter::repeat_n(block, bar_width));
                    rendered.push_str(&P::Theme::cleanup(&theme));
                }

                rendered.extend(std::iter::repeat_n(' ', remaining));
                rendered.push_str("\r\n");
            }

            rendered.extend(std::iter::repeat_n(' ', max_width + 1));
            rendered.push_str("╰");
            rendered.extend(std::iter::repeat_n('─', taken + 1));
            rendered.extend(std::iter::repeat_n(' ', remaining));
            rendered.push_str("\r\n");

            return rendered;
        }
    }
}
