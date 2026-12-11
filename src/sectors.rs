//! Friendly stock categories (Tech, Mining, Retail, Health, Energy …) built on TradingView's
//! 20 sectors, so the scanner can be filtered and every row can show where a stock belongs.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum Category {
    All,
    Tech,
    Mining,
    Energy,
    Health,
    Retail,
    Consumer,
    Finance,
    Industrials,
    Communications,
    Utilities,
    Other,
}

impl Category {
    pub const LIST: [Category; 12] = [
        Category::All,
        Category::Tech,
        Category::Mining,
        Category::Energy,
        Category::Health,
        Category::Retail,
        Category::Consumer,
        Category::Finance,
        Category::Industrials,
        Category::Communications,
        Category::Utilities,
        Category::Other,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Category::All => "All",
            Category::Tech => "Tech",
            Category::Mining => "Mining & materials",
            Category::Energy => "Energy",
            Category::Health => "Health",
            Category::Retail => "Retail",
            Category::Consumer => "Consumer",
            Category::Finance => "Finance",
            Category::Industrials => "Industrials",
            Category::Communications => "Communications",
            Category::Utilities => "Utilities",
            Category::Other => "Other",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Category::All => "★",
            Category::Tech => "💻",
            Category::Mining => "⛏",
            Category::Energy => "⚡",
            Category::Health => "✚",
            Category::Retail => "🏷",
            Category::Consumer => "🏠",
            Category::Finance => "🏦",
            Category::Industrials => "🏭",
            Category::Communications => "📡",
            Category::Utilities => "💡",
            Category::Other => "•",
        }
    }

    /// The TradingView sectors in this category (empty for All).
    pub fn tv_sectors(&self) -> &'static [&'static str] {
        match self {
            Category::All => &[],
            Category::Tech => &["Electronic Technology", "Technology Services"],
            Category::Mining => &["Non-Energy Minerals", "Process Industries"],
            Category::Energy => &["Energy Minerals"],
            Category::Health => &["Health Technology", "Health Services"],
            Category::Retail => &["Retail Trade"],
            Category::Consumer => &["Consumer Durables", "Consumer Non-Durables", "Consumer Services"],
            Category::Finance => &["Finance"],
            Category::Industrials => &["Producer Manufacturing", "Industrial Services", "Commercial Services", "Distribution Services", "Transportation"],
            Category::Communications => &["Communications"],
            Category::Utilities => &["Utilities"],
            Category::Other => &["Miscellaneous"],
        }
    }

    /// TipRanks' sector keyword for its top-stock lists, where one exists.
    pub fn tipranks_sector(&self) -> &'static str {
        match self {
            Category::Tech => "technology",
            Category::Mining => "materials",
            Category::Energy => "energy",
            Category::Health => "healthcare",
            Category::Retail | Category::Consumer => "consumercyclical",
            Category::Finance => "financial",
            Category::Industrials => "industrials",
            Category::Communications => "services",
            Category::Utilities => "utilities",
            Category::All | Category::Other => "",
        }
    }

    pub fn from_label(s: &str) -> Category {
        Category::LIST.iter().copied().find(|c| c.label().eq_ignore_ascii_case(s)).unwrap_or(Category::All)
    }

    /// Accent colour (r, g, b) used for this category's tag.
    pub fn rgb(&self) -> (u8, u8, u8) {
        match self {
            Category::All => (140, 150, 168),
            Category::Tech => (66, 153, 245),
            Category::Mining => (196, 140, 90),
            Category::Energy => (242, 163, 43),
            Category::Health => (22, 178, 130),
            Category::Retail => (236, 105, 170),
            Category::Consumer => (167, 128, 245),
            Category::Finance => (64, 190, 200),
            Category::Industrials => (150, 160, 120),
            Category::Communications => (110, 130, 240),
            Category::Utilities => (230, 200, 60),
            Category::Other => (140, 150, 168),
        }
    }
}

/// Category of a TradingView sector name.
pub fn of_sector(sector: &str) -> Category {
    Category::LIST[1..].iter().copied().find(|c| c.tv_sectors().iter().any(|s| s.eq_ignore_ascii_case(sector))).unwrap_or(Category::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_sectors() {
        assert_eq!(of_sector("Electronic Technology"), Category::Tech);
        assert_eq!(of_sector("Non-Energy Minerals"), Category::Mining);
        assert_eq!(of_sector("Retail Trade"), Category::Retail);
        assert_eq!(of_sector("Energy Minerals"), Category::Energy);
        assert_eq!(of_sector(""), Category::Other);
        assert_eq!(Category::from_label("health"), Category::Health);
    }
}
