// Gregorian days since 1970-01-01 (FAT dates are in 1980..=2107).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year / 400;
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

/// Decode a FAT directory timestamp to Unix seconds (zero if absent/invalid).
/// FAT lacks timezone information; retain the stored wall-clock date and time,
/// following Vibra's RTC convention of applying no timezone offset.
pub(super) fn decode(date: u16, time: u16, creation_subsecond: Option<u8>) -> u64 {
    let year = i64::from(1980 + (date >> 9));
    let month = i64::from((date >> 5) & 0x0f);
    let day = i64::from(date & 0x1f);
    let hour = u64::from(time >> 11);
    let minute = u64::from((time >> 5) & 0x3f);
    let two_seconds = u64::from(time & 0x1f);
    let subsecond = creation_subsecond.unwrap_or(0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return 0,
    };
    if day == 0
        || day > days_in_month
        || hour > 23
        || minute > 59
        || two_seconds > 29
        || subsecond > 199
    {
        return 0;
    }
    // FAT's creation byte counts hundredths of a second in a 2-second interval.
    let second = 2 * two_seconds + u64::from(subsecond / 100);
    days_from_civil(year, month, day) as u64 * 86_400 + hour * 3600 + minute * 60 + second
}
