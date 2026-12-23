//! APScheduler 3.11 `CronTrigger` equivalent used by `parse_schedule`.
//!
//! Only the pure trigger semantics are ported: field parsing/validation,
//! `next_fire_time`, and fixed-offset app-timezone arithmetic.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Timelike};
use regex::Regex;

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldName {
    Year,
    Month,
    Day,
    Week,
    DayOfWeek,
    Hour,
    Minute,
    Second,
}

impl FieldName {
    const ORDER: [FieldName; 8] = [
        FieldName::Year,
        FieldName::Month,
        FieldName::Day,
        FieldName::Week,
        FieldName::DayOfWeek,
        FieldName::Hour,
        FieldName::Minute,
        FieldName::Second,
    ];

    fn as_str(self) -> &'static str {
        match self {
            FieldName::Year => "year",
            FieldName::Month => "month",
            FieldName::Day => "day",
            FieldName::Week => "week",
            FieldName::DayOfWeek => "day_of_week",
            FieldName::Hour => "hour",
            FieldName::Minute => "minute",
            FieldName::Second => "second",
        }
    }

    fn min_value(self) -> i64 {
        match self {
            FieldName::Year => 1970,
            FieldName::Month => 1,
            FieldName::Day => 1,
            FieldName::Week => 1,
            FieldName::DayOfWeek => 0,
            FieldName::Hour => 0,
            FieldName::Minute => 0,
            FieldName::Second => 0,
        }
    }

    fn max_value(self) -> i64 {
        match self {
            FieldName::Year => 9999,
            FieldName::Month => 12,
            FieldName::Day => 31,
            FieldName::Week => 53,
            FieldName::DayOfWeek => 6,
            FieldName::Hour => 23,
            FieldName::Minute => 59,
            FieldName::Second => 59,
        }
    }

    fn default_value(self) -> &'static str {
        match self {
            FieldName::Year => "*",
            FieldName::Month => "1",
            FieldName::Day => "1",
            FieldName::Week => "*",
            FieldName::DayOfWeek => "*",
            FieldName::Hour => "0",
            FieldName::Minute => "0",
            FieldName::Second => "0",
        }
    }

    fn is_real(self) -> bool {
        !matches!(self, FieldName::Week | FieldName::DayOfWeek)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    All {
        step: Option<i64>,
    },
    Range {
        first: i64,
        last: Option<i64>,
        step: Option<i64>,
    },
    WeekdayPosition {
        option: i64,
        weekday: i64,
    },
    LastDay,
}

static ALL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\*(?:/(\d+))?$").unwrap());
static RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+)(?:-(\d+))?(?:/(\d+))?$").unwrap());
static NAME_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z]+)(?:-([a-z]+))?").unwrap());
static WEEKDAY_POSITION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(1st|2nd|3rd|4th|5th|last) +(\d+|\w+)").unwrap());
static LAST_DAY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^last").unwrap());

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn field_min_static(name: FieldName) -> i64 {
    name.min_value()
}

fn field_max_static(name: FieldName) -> i64 {
    name.max_value()
}

fn static_range(name: FieldName) -> i64 {
    field_max_static(name) - field_min_static(name)
}

fn compile_error(expr: &str, message: &str) -> String {
    format!("Error validating expression '{expr}': {message}")
}

fn validate_range_static(name: FieldName, expr: &str, step: Option<i64>) -> Result<(), String> {
    if let Some(step) = step {
        let value_range = static_range(name);
        if step > value_range {
            return Err(compile_error(
                expr,
                &format!(
                    "the step value ({step}) is higher than the total range of the expression ({value_range})"
                ),
            ));
        }
    }
    Ok(())
}

fn compile_expression(name: FieldName, expr: &str) -> Result<Expr, String> {
    if let Some(captures) = ALL_RE.captures(expr) {
        let step = captures.get(1).and_then(|m| m.as_str().parse::<i64>().ok());
        if step == Some(0) {
            return Err("Increment must be higher than 0".to_string());
        }
        validate_range_static(name, expr, step)?;
        return Ok(Expr::All { step });
    }
    if let Some(captures) = RANGE_RE.captures(expr) {
        let first = captures
            .get(1)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .ok_or_else(|| "Unrecognized expression".to_string())?;
        let raw_last = captures.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
        let step = captures.get(3).and_then(|m| m.as_str().parse::<i64>().ok());
        if step == Some(0) {
            return Err("Increment must be higher than 0".to_string());
        }
        let last = if raw_last.is_none() && step.is_none() {
            Some(first)
        } else {
            raw_last
        };
        if let Some(last_value) = last
            && first > last_value
        {
            return Err(
                "The minimum value in a range must not be higher than the maximum".to_string(),
            );
        }
        validate_range_static(name, expr, step)?;
        if first < field_min_static(name) {
            return Err(compile_error(
                expr,
                &format!(
                    "the first value ({first}) is lower than the minimum value ({})",
                    field_min_static(name)
                ),
            ));
        }
        if let Some(last_value) = last
            && last_value > field_max_static(name)
        {
            return Err(compile_error(
                expr,
                &format!(
                    "the last value ({last_value}) is higher than the maximum value ({})",
                    field_max_static(name)
                ),
            ));
        }
        if let Some(step_value) = step {
            // Python uses `self.last or MAX_VALUES[name]`, so a numeric 0 last
            // value falls back to the field maximum.
            let effective_last = match last {
                Some(last_value) if last_value != 0 => last_value,
                _ => field_max_static(name),
            };
            let value_range = effective_last - first;
            if step_value > value_range {
                return Err(compile_error(
                    expr,
                    &format!(
                        "the step value ({step_value}) is higher than the total range of the expression ({value_range})"
                    ),
                ));
            }
        }
        return Ok(Expr::Range { first, last, step });
    }

    match name {
        FieldName::Day => {
            if let Some(captures) = WEEKDAY_POSITION_RE.captures(expr) {
                let option_name = captures
                    .get(1)
                    .map(|m| m.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let weekday_name = captures.get(2).map(|m| m.as_str()).unwrap_or("");
                let option = match option_name.as_str() {
                    "1st" => 0,
                    "2nd" => 1,
                    "3rd" => 2,
                    "4th" => 3,
                    "5th" => 4,
                    "last" => 5,
                    other => {
                        return Err(format!("Invalid weekday position \"{other}\""));
                    }
                };
                let weekday_lower = weekday_name.to_lowercase();
                let weekday = WEEKDAYS
                    .iter()
                    .position(|w| *w == weekday_lower)
                    .ok_or_else(|| format!("Invalid weekday name \"{weekday_name}\""))?
                    as i64;
                return Ok(Expr::WeekdayPosition { option, weekday });
            }
            if LAST_DAY_RE.is_match(expr) {
                return Ok(Expr::LastDay);
            }
        }
        FieldName::DayOfWeek => {
            if let Some(captures) = NAME_RANGE_RE.captures(expr) {
                let first_name = captures.get(1).map(|m| m.as_str()).unwrap_or("");
                let last_name = captures.get(2).map(|m| m.as_str());
                let first_lower = first_name.to_lowercase();
                let first = WEEKDAYS
                    .iter()
                    .position(|w| *w == first_lower)
                    .ok_or_else(|| format!("Invalid weekday name \"{first_name}\""))?
                    as i64;
                let raw_last = match last_name {
                    Some(value) => {
                        let lower = value.to_lowercase();
                        Some(
                            WEEKDAYS
                                .iter()
                                .position(|w| *w == lower)
                                .ok_or_else(|| format!("Invalid weekday name \"{value}\""))?
                                as i64,
                        )
                    }
                    None => None,
                };
                let last = if raw_last.is_none() {
                    Some(first)
                } else {
                    raw_last
                };
                if let Some(last_value) = last
                    && first > last_value
                {
                    return Err(
                        "The minimum value in a range must not be higher than the maximum"
                            .to_string(),
                    );
                }
                return Ok(Expr::Range {
                    first,
                    last,
                    step: None,
                });
            }
        }
        FieldName::Month => {
            if let Some(captures) = NAME_RANGE_RE.captures(expr) {
                let first_name = captures.get(1).map(|m| m.as_str()).unwrap_or("");
                let last_name = captures.get(2).map(|m| m.as_str());
                let first_lower = first_name.to_lowercase();
                let first = MONTHS
                    .iter()
                    .position(|m| *m == first_lower)
                    .ok_or_else(|| format!("Invalid month name \"{first_name}\""))?
                    as i64
                    + 1;
                let raw_last = match last_name {
                    Some(value) => {
                        let lower = value.to_lowercase();
                        Some(
                            MONTHS
                                .iter()
                                .position(|m| *m == lower)
                                .ok_or_else(|| format!("Invalid month name \"{value}\""))?
                                as i64
                                + 1,
                        )
                    }
                    None => None,
                };
                let last = if raw_last.is_none() {
                    Some(first)
                } else {
                    raw_last
                };
                if let Some(last_value) = last
                    && first > last_value
                {
                    return Err(
                        "The minimum value in a range must not be higher than the maximum"
                            .to_string(),
                    );
                }
                return Ok(Expr::Range {
                    first,
                    last,
                    step: None,
                });
            }
        }
        _ => {}
    }

    Err(format!(
        "Unrecognized expression \"{expr}\" for field \"{}\"",
        name.as_str()
    ))
}

fn split_field_expressions(exprs: &str) -> Vec<&str> {
    let stripped = exprs.trim();
    stripped
        .split(',')
        .map(|part| part.trim_matches(' '))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
struct Field {
    name: FieldName,
    is_default: bool,
    source: String,
    expressions: Vec<Expr>,
}

impl Field {
    fn new(name: FieldName, exprs: &str, is_default: bool) -> Result<Self, String> {
        let mut expressions = Vec::new();
        for expr in split_field_expressions(exprs) {
            expressions.push(compile_expression(name, expr)?);
        }
        Ok(Self {
            name,
            is_default,
            source: exprs.trim().to_string(),
            expressions,
        })
    }

    fn get_min(&self) -> i64 {
        self.name.min_value()
    }

    fn get_max(&self, date: &DateTime<FixedOffset>) -> i64 {
        match self.name {
            FieldName::Day => days_in_month(date.year() as i64, date.month() as i64),
            _ => self.name.max_value(),
        }
    }

    fn get_value(&self, date: &DateTime<FixedOffset>) -> i64 {
        match self.name {
            FieldName::Year => date.year() as i64,
            FieldName::Month => date.month() as i64,
            FieldName::Day => date.day() as i64,
            FieldName::Week => date.iso_week().week() as i64,
            FieldName::DayOfWeek => date.weekday().num_days_from_monday() as i64,
            FieldName::Hour => date.hour() as i64,
            FieldName::Minute => date.minute() as i64,
            FieldName::Second => date.second() as i64,
        }
    }

    fn get_next_value(&self, date: &DateTime<FixedOffset>) -> Option<i64> {
        let mut smallest: Option<i64> = None;
        for expr in &self.expressions {
            let value = expr.get_next_value(date, self);
            if smallest.is_none() || value.is_some_and(|v| v < smallest.unwrap()) {
                smallest = value;
            }
        }
        smallest
    }
}

impl Expr {
    fn get_next_value(&self, date: &DateTime<FixedOffset>, field: &Field) -> Option<i64> {
        match self {
            Expr::All { step } => {
                let start = field.get_value(date).max(field.get_min());
                let minval = field.get_min();
                let maxval = field.get_max(date);
                let next = match step {
                    Some(step) => {
                        let distance = (step - (start - minval) % step) % step;
                        start + distance
                    }
                    None => start,
                };
                if next <= maxval { Some(next) } else { None }
            }
            Expr::Range { first, last, step } => {
                let startval = field.get_value(date);
                let minval = field.get_min().max(*first);
                let maxval = match last {
                    Some(last_value) => field.get_max(date).min(*last_value),
                    None => field.get_max(date),
                };
                let mut nextval = minval.max(startval);
                if let Some(step_value) = step {
                    let distance = (step_value - (nextval - minval) % step_value) % step_value;
                    nextval += distance;
                }
                if nextval <= maxval {
                    Some(nextval)
                } else {
                    None
                }
            }
            Expr::WeekdayPosition { option, weekday } => {
                let year = date.year() as i64;
                let month = date.month() as i64;
                let last_day = days_in_month(year, month);
                let first_day_wday = NaiveDate::from_ymd_opt(date.year(), date.month(), 1)
                    .map(|d| d.weekday().num_days_from_monday() as i64)
                    .unwrap_or(0);
                let mut first_hit_day = *weekday - first_day_wday + 1;
                if first_hit_day <= 0 {
                    first_hit_day += 7;
                }
                let target_day = if *option < 5 {
                    first_hit_day + option * 7
                } else {
                    first_hit_day + ((last_day - first_hit_day) / 7) * 7
                };
                if target_day <= last_day && target_day >= date.day() as i64 {
                    Some(target_day)
                } else {
                    None
                }
            }
            Expr::LastDay => Some(days_in_month(date.year() as i64, date.month() as i64)),
        }
    }
}

fn build_datetime(
    values: &[Option<i64>],
    fields: &[Field],
    app: FixedOffset,
) -> Option<DateTime<FixedOffset>> {
    let mut year = None;
    let mut month = None;
    let mut day = None;
    let mut hour = None;
    let mut minute = None;
    let mut second = None;
    for (idx, field) in fields.iter().enumerate() {
        let value = values[idx];
        match field.name {
            FieldName::Year => year = value,
            FieldName::Month => month = value,
            FieldName::Day => day = value,
            FieldName::Hour => hour = value,
            FieldName::Minute => minute = value,
            FieldName::Second => second = value,
            FieldName::Week | FieldName::DayOfWeek => {}
        }
    }
    let date = NaiveDate::from_ymd_opt(year? as i32, month? as u32, day? as u32)?;
    let naive = date.and_hms_opt(hour? as u32, minute? as u32, second? as u32)?;
    app.from_local_datetime(&naive).single()
}

fn datetime_ceil(dateval: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
    let nanos = dateval.timestamp_subsec_nanos();
    if nanos > 0 {
        dateval + Duration::nanoseconds(1_000_000_000_i64 - nanos as i64)
    } else {
        dateval
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CronTrigger {
    fields: Vec<Field>,
}

impl CronTrigger {
    /// Construct with explicit APScheduler field values (None means omitted).
    /// Order: year, month, day, week, day_of_week, hour, minute, second.
    pub fn new(provided: [Option<&str>; 8]) -> Result<Self, String> {
        let mut remaining = provided.iter().filter(|value| value.is_some()).count();
        let mut assign_defaults = false;
        let mut fields = Vec::with_capacity(8);
        for (idx, name) in FieldName::ORDER.iter().enumerate() {
            let (exprs, is_default) = if let Some(value) = provided[idx] {
                remaining -= 1;
                assign_defaults = remaining == 0;
                (value.to_string(), false)
            } else if assign_defaults {
                (name.default_value().to_string(), true)
            } else {
                ("*".to_string(), true)
            };
            fields.push(Field::new(*name, &exprs, is_default)?);
        }
        Ok(Self { fields })
    }

    pub fn from_cron_fields(
        minute: &str,
        hour: &str,
        day: &str,
        month: &str,
        day_of_week: &str,
    ) -> Result<Self, String> {
        Self::new([
            None,
            Some(month),
            Some(day),
            None,
            Some(day_of_week),
            Some(hour),
            Some(minute),
            None,
        ])
    }

    /// APScheduler-style field snapshot: ``(name, expression, is_default)``
    /// for the eight fields in canonical order.
    pub fn field_strings(&self) -> Vec<(&'static str, String, bool)> {
        self.fields
            .iter()
            .map(|field| (field.name.as_str(), field.source.clone(), field.is_default))
            .collect()
    }

    /// Equivalent of APScheduler ``str(CronTrigger)``.
    pub fn cron_repr(&self) -> String {
        let options: Vec<String> = self
            .fields
            .iter()
            .filter(|field| !field.is_default)
            .map(|field| format!("{}='{}'", field.name.as_str(), field.source))
            .collect();
        format!("cron[{}]", options.join(", "))
    }

    fn set_field_value(
        &self,
        date: &DateTime<FixedOffset>,
        fieldnum: i64,
        new_value: i64,
        app: FixedOffset,
    ) -> Option<DateTime<FixedOffset>> {
        let mut values = vec![None; self.fields.len()];
        for (idx, field) in self.fields.iter().enumerate() {
            if !field.name.is_real() {
                continue;
            }
            let idx_i = idx as i64;
            let value = if idx_i < fieldnum {
                field.get_value(date)
            } else if idx_i > fieldnum {
                field.get_min()
            } else {
                new_value
            };
            values[idx] = Some(value);
        }
        build_datetime(&values, &self.fields, app)
    }

    fn increment_field_value(
        &self,
        date: &DateTime<FixedOffset>,
        target_fieldnum: i64,
        app: FixedOffset,
    ) -> Option<(DateTime<FixedOffset>, i64)> {
        let mut values = vec![None; self.fields.len()];
        let mut fieldnum = target_fieldnum;
        let len = self.fields.len() as i64;
        let mut i: i64 = 0;
        while i < len {
            if i < 0 {
                break;
            }
            let idx = i as usize;
            let field = &self.fields[idx];
            if !field.name.is_real() {
                if i == fieldnum {
                    fieldnum -= 1;
                    if i > 0 {
                        i -= 1;
                    }
                } else {
                    i += 1;
                }
                continue;
            }
            if i < fieldnum {
                values[idx] = Some(field.get_value(date));
                i += 1;
            } else if i > fieldnum {
                values[idx] = Some(field.get_min());
                i += 1;
            } else {
                let value = field.get_value(date);
                let maxval = field.get_max(date);
                if value == maxval {
                    fieldnum -= 1;
                    if i > 0 {
                        i -= 1;
                    }
                } else {
                    values[idx] = Some(value + 1);
                    i += 1;
                }
            }
        }
        let new_date = build_datetime(&values, &self.fields, app)?;
        Some((new_date, fieldnum))
    }

    /// Equivalent of APScheduler `CronTrigger.get_next_fire_time(previous, now)`.
    pub fn next_fire_time(
        &self,
        previous: Option<DateTime<FixedOffset>>,
        now: DateTime<FixedOffset>,
    ) -> Option<DateTime<FixedOffset>> {
        let app = crate::rt::state::app_offset();
        let now_app = now.with_timezone(&app);
        let start_date = if let Some(previous_time) = previous {
            let previous_plus = (previous_time + Duration::microseconds(1)).with_timezone(&app);
            let min_chosen = if now_app < previous_plus {
                now_app
            } else {
                previous_plus
            };
            let previous_app = previous_time.with_timezone(&app);
            if min_chosen == previous_app {
                min_chosen + Duration::microseconds(1)
            } else {
                min_chosen
            }
        } else {
            now_app
        };
        let mut next_date = datetime_ceil(start_date);
        let mut fieldnum: i64 = 0;
        while fieldnum >= 0 && (fieldnum as usize) < self.fields.len() {
            let idx = fieldnum as usize;
            let field = &self.fields[idx];
            let curr = field.get_value(&next_date);
            let nxt = field.get_next_value(&next_date);
            match nxt {
                None => {
                    let (new_date, new_fieldnum) =
                        self.increment_field_value(&next_date, fieldnum - 1, app)?;
                    next_date = new_date;
                    fieldnum = new_fieldnum;
                }
                Some(value) if value > curr => {
                    if field.name.is_real() {
                        next_date = self.set_field_value(&next_date, fieldnum, value, app)?;
                        fieldnum += 1;
                    } else {
                        let (new_date, new_fieldnum) =
                            self.increment_field_value(&next_date, fieldnum, app)?;
                        next_date = new_date;
                        fieldnum = new_fieldnum;
                    }
                }
                _ => {
                    fieldnum += 1;
                }
            }
        }
        if fieldnum >= 0 { Some(next_date) } else { None }
    }
}
