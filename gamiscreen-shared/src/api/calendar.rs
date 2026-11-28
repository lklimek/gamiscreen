use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CalendarMode {
    #[default]
    Blocked,
    Earned,
    Free,
}

/// Day is a weekly ISO weekday (1 through 7) or a family-local ISO date.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct CalendarWindow {
    pub day: String,
    pub start: u16,
    pub end: u16,
    pub mode: CalendarMode,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct CalendarPlan {
    pub revision: i32,
    pub windows: Vec<CalendarWindow>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct CalendarView {
    pub plan: CalendarPlan,
    pub timezone: String,
    pub mode: CalendarMode,
    pub credit_minutes: i32,
    pub today_minutes: i32,
    pub allowed: bool,
    pub today_free: i32,
    pub today_earned: i32,
    pub today_blocked: i32,
    pub today_charged: i32,
}
