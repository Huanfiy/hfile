use crate::config::Config;

// Grid child padding (4) + card border (1) and padding (4), on both sides.
const INSET: u32 = 18;
const STEP: u32 = 18;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GridLayout {
    pub columns: u32,
    pub width: u32,
    pub large: bool,
}

impl GridLayout {
    pub fn new(cfg: &Config, available: u32) -> Self {
        let limit = auto_limit(available);
        if let Some(columns) = cfg.grid_columns {
            // On a narrower window temporarily fit fewer columns without
            // changing the saved zoom. One column always follows the window.
            let columns = columns.min(auto_columns(available, limit));
            return Self {
                columns,
                width: (available / columns)
                    .saturating_sub(INSET)
                    .max(Config::MIN_THUMB),
                large: true,
            };
        }
        let width = cfg.thumb_size.min(limit);
        Self {
            columns: auto_columns(available, width),
            width,
            large: false,
        }
    }
}

fn auto_limit(available: u32) -> u32 {
    (available / 2)
        .saturating_sub(INSET)
        .clamp(Config::MIN_THUMB, Config::AUTO_THUMB_LIMIT)
}

fn auto_columns(available: u32, width: u32) -> u32 {
    (available / (width + INSET)).clamp(2, 16)
}

// Keep fine-grained pixel steps at normal sizes, then move one column per
// notch. No long run of identical one-column layouts when zooming back out.
pub(super) fn step(cfg: &mut Config, available: u32, enlarge: bool) -> bool {
    let layout = GridLayout::new(cfg, available);
    let limit = auto_limit(available);
    match (layout.large, enlarge) {
        (false, true) if layout.width < limit => cfg.thumb_size = (layout.width + STEP).min(limit),
        (false, false) => {
            if layout.width == Config::MIN_THUMB {
                return false;
            }
            cfg.thumb_size = (layout.width - STEP).max(Config::MIN_THUMB);
        }
        (_, true) => {
            if layout.columns == 1 {
                return false;
            }
            cfg.grid_columns = Some(layout.columns - 1);
        }
        (true, false) => {
            let next = layout.columns + 1;
            cfg.grid_columns = (next < auto_columns(available, limit)).then_some(next);
            cfg.thumb_size = limit;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_to_single_column_and_back_across_resizes() {
        for width in [610, 1214, 3814] {
            let mut cfg = Config::default();
            for _ in 0..32 {
                if !step(&mut cfg, width, true) {
                    break;
                }
            }
            assert_eq!(GridLayout::new(&cfg, width).columns, 1);
            assert_eq!(GridLayout::new(&cfg, width).width, width - INSET);
            assert!(!step(&mut cfg, width, true));
            assert!(step(&mut cfg, width, false));
            assert_eq!(GridLayout::new(&cfg, width).columns, 2);
        }
    }

    #[test]
    fn saved_columns_follow_the_window_without_a_horizontal_overflow() {
        let mut cfg = Config {
            grid_columns: Some(2),
            ..Config::default()
        };
        assert_eq!(GridLayout::new(&cfg, 610).columns, 2);
        assert!(step(&mut cfg, 3814, true));
        let text = toml::to_string(&cfg).unwrap();
        let mut cfg: Config = toml::from_str(&text).unwrap();
        cfg.sanitize();
        assert_eq!(GridLayout::new(&cfg, 610).width, 610 - INSET);
        assert!(step(&mut cfg, 610, false));
        assert_eq!(GridLayout::new(&cfg, 610).columns, 2);
        assert_eq!(cfg.grid_columns, None);
    }
}
