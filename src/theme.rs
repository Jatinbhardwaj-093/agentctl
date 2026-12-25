use ratatui::style::Color;

/// Color palette used across the TUI.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub accent: Color,
    pub green: Color,
    pub amber: Color,
    pub red: Color,
    pub lavender: Color,
    pub teal: Color,
    pub muted: Color,
    pub text: Color,
    pub text_dim: Color,
    pub text_strong: Color,
    pub bg_surface: Color,
    pub bg_select: Color,
}

pub const THEMES: &[Theme] = &[
    Theme {
        id: "terminal",
        name: "Terminal (Native)",
        description: "Uses your terminal's original ANSI colors",
        accent: Color::Cyan,
        green: Color::Green,
        amber: Color::Yellow,
        red: Color::Red,
        lavender: Color::Magenta,
        teal: Color::Cyan,
        muted: Color::DarkGray,
        text: Color::Reset,
        text_dim: Color::Gray,
        text_strong: Color::Reset,
        bg_surface: Color::Reset,
        bg_select: Color::DarkGray,
    },
    Theme {
        id: "tokyo-night",
        name: "Tokyo Night",
        description: "Cool midnight indigo with sky cyan accents",
        accent: Color::Rgb(125, 207, 255),
        green: Color::Rgb(158, 206, 106),
        amber: Color::Rgb(224, 175, 104),
        red: Color::Rgb(247, 118, 142),
        lavender: Color::Rgb(187, 154, 247),
        teal: Color::Rgb(115, 218, 202),
        muted: Color::Rgb(86, 95, 137),
        text: Color::Rgb(192, 202, 245),
        text_dim: Color::Rgb(130, 140, 180),
        text_strong: Color::Rgb(255, 255, 255),
        bg_surface: Color::Rgb(36, 40, 59),
        bg_select: Color::Rgb(45, 53, 80),
    },
    Theme {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        description: "Soothing pastel dark palette",
        accent: Color::Rgb(137, 180, 250),
        green: Color::Rgb(166, 227, 161),
        amber: Color::Rgb(249, 226, 175),
        red: Color::Rgb(243, 139, 168),
        lavender: Color::Rgb(203, 166, 247),
        teal: Color::Rgb(148, 226, 213),
        muted: Color::Rgb(108, 112, 134),
        text: Color::Rgb(205, 214, 244),
        text_dim: Color::Rgb(147, 153, 178),
        text_strong: Color::Rgb(245, 247, 255),
        bg_surface: Color::Rgb(49, 50, 68),
        bg_select: Color::Rgb(69, 71, 90),
    },
    Theme {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        description: "Warm retro groove with amber & aqua",
        accent: Color::Rgb(131, 165, 152),
        green: Color::Rgb(184, 187, 38),
        amber: Color::Rgb(250, 189, 47),
        red: Color::Rgb(251, 73, 52),
        lavender: Color::Rgb(211, 134, 155),
        teal: Color::Rgb(142, 192, 124),
        muted: Color::Rgb(146, 131, 116),
        text: Color::Rgb(235, 219, 178),
        text_dim: Color::Rgb(189, 174, 147),
        text_strong: Color::Rgb(251, 241, 199),
        bg_surface: Color::Rgb(60, 56, 54),
        bg_select: Color::Rgb(80, 73, 69),
    },
    Theme {
        id: "nord",
        name: "Nord",
        description: "Arctic bluish slate & frost highlights",
        accent: Color::Rgb(136, 192, 208),
        green: Color::Rgb(163, 190, 140),
        amber: Color::Rgb(235, 203, 139),
        red: Color::Rgb(191, 97, 106),
        lavender: Color::Rgb(180, 142, 173),
        teal: Color::Rgb(143, 188, 187),
        muted: Color::Rgb(103, 118, 145),
        text: Color::Rgb(216, 222, 233),
        text_dim: Color::Rgb(159, 170, 190),
        text_strong: Color::Rgb(236, 239, 244),
        bg_surface: Color::Rgb(59, 66, 82),
        bg_select: Color::Rgb(67, 76, 94),
    },
    Theme {
        id: "dracula",
        name: "Dracula",
        description: "Classic dark violet with neon accents",
        accent: Color::Rgb(139, 233, 253),
        green: Color::Rgb(80, 250, 123),
        amber: Color::Rgb(241, 250, 140),
        red: Color::Rgb(255, 85, 85),
        lavender: Color::Rgb(189, 147, 249),
        teal: Color::Rgb(139, 233, 253),
        muted: Color::Rgb(98, 114, 164),
        text: Color::Rgb(248, 248, 242),
        text_dim: Color::Rgb(180, 188, 214),
        text_strong: Color::Rgb(255, 255, 255),
        bg_surface: Color::Rgb(68, 71, 90),
        bg_select: Color::Rgb(79, 84, 110),
    },
    Theme {
        id: "solarized-dark",
        name: "Solarized Dark",
        description: "Precision teal & warm sand contrast",
        accent: Color::Rgb(38, 139, 210),
        green: Color::Rgb(133, 153, 0),
        amber: Color::Rgb(181, 137, 0),
        red: Color::Rgb(220, 50, 47),
        lavender: Color::Rgb(108, 113, 196),
        teal: Color::Rgb(42, 161, 152),
        muted: Color::Rgb(88, 110, 117),
        text: Color::Rgb(147, 161, 161),
        text_dim: Color::Rgb(131, 148, 150),
        text_strong: Color::Rgb(238, 232, 213),
        bg_surface: Color::Rgb(7, 54, 66),
        bg_select: Color::Rgb(14, 70, 84),
    },
    Theme {
        id: "light",
        name: "Paper Light",
        description: "High-contrast palette for light terminals",
        accent: Color::Rgb(0, 102, 204),
        green: Color::Rgb(26, 127, 55),
        amber: Color::Rgb(154, 103, 0),
        red: Color::Rgb(207, 34, 46),
        lavender: Color::Rgb(130, 80, 223),
        teal: Color::Rgb(15, 118, 110),
        muted: Color::Rgb(110, 119, 129),
        text: Color::Rgb(31, 35, 40),
        text_dim: Color::Rgb(87, 96, 106),
        text_strong: Color::Rgb(0, 0, 0),
        bg_surface: Color::Rgb(234, 238, 242),
        bg_select: Color::Rgb(208, 215, 222),
    },
];

pub fn by_id(id: &str) -> Option<&'static Theme> {
    let q = id.trim().to_lowercase();
    THEMES
        .iter()
        .find(|t| t.id == q || t.name.to_lowercase() == q)
}

pub fn resolve_or_default(id: Option<&str>) -> &'static Theme {
    id.and_then(by_id).unwrap_or(&THEMES[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_terminal_theme_by_default() {
        assert_eq!(resolve_or_default(None).id, "terminal");
        assert_eq!(resolve_or_default(Some("unknown")).id, "terminal");
    }

    #[test]
    fn finds_themes_by_id_and_name() {
        assert_eq!(by_id("tokyo-night").unwrap().id, "tokyo-night");
        assert_eq!(by_id("Gruvbox Dark").unwrap().id, "gruvbox-dark");
        assert_eq!(by_id("terminal").unwrap().text, Color::Reset);
    }
}
