//! Short Syntax 全语法矩阵（含中文标点 / 日期边界 / 全角标记）。
//! “今天”参数化为 2026-12-26（周六），东八区。

use chrono::{FixedOffset, NaiveDate, TimeZone, Utc};
use kejian_core::contracts::NoteDirectiveText;
use kejian_core::short_syntax::{ParseContext, format_duration, parse, parse_date_word, parse_duration};

fn ctx() -> ParseContext {
    ParseContext::new(
        NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
        Utc.with_ymd_and_hms(2026, 12, 26, 8, 0, 0).unwrap(),
        FixedOffset::east_opt(8 * 3600).unwrap(),
    )
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

#[test]
fn matrix_tags_and_fullwidth() {
    let c = ctx();
    // 半角 + 全角井号混排。
    let out = parse("#a ＃标签 #b2", &c);
    assert_eq!(out.tags, vec!["a", "标签", "b2"]);
    assert!(out.title.is_empty());
    // # 后空标记不吞标题。
    let out2 = parse("# 空标记是标题", &c);
    assert!(out2.tags.is_empty());
    assert_eq!(out2.title, "# 空标记是标题");
}

#[test]
fn matrix_project_markers() {
    let c = ctx();
    let out = parse("＋中文项目 fix bug +english", &c);
    // 两个 + 标记：后者覆盖前者（单一项目字段）。
    assert_eq!(out.project.as_deref(), Some("english"));
    assert_eq!(out.title, "fix bug");
}

#[test]
fn matrix_durations() {
    let c = ctx();
    let out = parse("任务 30m", &c);
    assert_eq!(out.estimate_minutes, Some(30));
    let out = parse("任务 1h30m", &c);
    assert_eq!(out.estimate_minutes, Some(90));
    let out = parse("任务 2:00", &c);
    assert_eq!(out.estimate_minutes, Some(120));
    // 最后一个生效。
    let out = parse("任务 30m 1h", &c);
    assert_eq!(out.estimate_minutes, Some(60));
    // 纯数字不是时长。
    let out = parse("版本 123 发布", &c);
    assert_eq!(out.estimate_minutes, None);
    assert_eq!(out.title, "版本 123 发布");
    // 时长格式化往返。
    for m in [30, 60, 90, 125, 600] {
        assert_eq!(parse_duration(&format_duration(m)), Some(m));
    }
}

#[test]
fn matrix_dates_with_boundaries() {
    let today = d(2026, 12, 26);
    // 年边界：2026-12-31 + 1 = 2027-01-01。
    assert_eq!(parse_date_word("2026-12-31", today), Some(d(2026, 12, 31)));
    // 周边界：周六的"下周六" = 7 天后（今天即周六 → 今天）。
    assert_eq!(parse_date_word("周六", today), Some(today));
    assert_eq!(parse_date_word("周日", today), Some(d(2026, 12, 27)));
    // 周日问"周一"= 明天。
    let sunday = d(2026, 12, 27);
    assert_eq!(parse_date_word("周一", sunday), Some(d(2026, 12, 28)));
    // 月边界：12-31 的明天跨年。
    let nye = d(2026, 12, 31);
    assert_eq!(parse_date_word("明天", nye), Some(d(2027, 1, 1)));
    // 数字周与中文周等价。
    assert_eq!(parse_date_word("周5", today), parse_date_word("周五", today));

    let c = ctx();
    let out = parse("事 ＠后天", &c);
    assert_eq!(out.date, Some(d(2026, 12, 28)));
}

#[test]
fn matrix_deadline_variants() {
    let c = ctx();
    let out = parse("任务 ！2027-01-15", &c);
    assert_eq!(out.deadline, Some(d(2027, 1, 15)));
    let out = parse("任务 !周五", &c);
    assert_eq!(out.deadline, Some(d(2027, 1, 1)));
    let out = parse("任务 !明天", &c);
    assert_eq!(out.deadline, Some(d(2026, 12, 27)));
    // 日期与截止可并存。
    let out = parse("任务 @明天 !今天", &c);
    assert_eq!(out.date, Some(d(2026, 12, 27)));
    assert_eq!(out.deadline, Some(d(2026, 12, 26)));
}

#[test]
fn matrix_time_range_utc_conversion() {
    let c = ctx();
    // 当日区间（东八区 09:00-10:30 → UTC 01:00-02:30）。
    let out = parse("会 @time 09:00-10:30", &c);
    let r = out.time.unwrap();
    assert_eq!(r.start.to_rfc3339(), "2026-12-26T01:00:00+00:00");
    assert_eq!(r.end.to_rfc3339(), "2026-12-26T02:30:00+00:00");

    // 全角冒号 + 全角连接号（字母数字半角）。
    let out = parse("会 @time ０９：００－１０：００", &c);
    // 全角数字冒号连接号解析失败回落标题（不 panic，且保留原文全角标点不静默改写）。
    assert!(out.time.is_none());
    assert!(out.title.contains("０９：００"), "{}", out.title);

    // 显式日期前缀。
    let out = parse("会 @time 2026-12-27 22:00-23:00", &c);
    let r = out.time.unwrap();
    assert_eq!(r.start.to_rfc3339(), "2026-12-27T14:00:00+00:00");

    // 跨天（22:00-02:00 = 4h）。
    let out = parse("值班 @time 22:00-02:00", &c);
    let r = out.time.unwrap();
    assert_eq!((r.end - r.start).num_hours(), 4);

    // @周X + @time 组合。
    let out = parse("检查 @周一 @time 09:00-09:15", &c);
    let r = out.time.unwrap();
    assert_eq!(r.start.to_rfc3339(), "2026-12-28T01:00:00+00:00");
}

#[test]
fn matrix_relative_duration_time() {
    let c = ctx();
    let out = parse("编码 @time @45m 备注", &c);
    assert_eq!(out.title, "编码 备注", "语法 token 前后正文都保留");
    let r = out.time.unwrap();
    assert_eq!(r.start, c.now);
    assert_eq!((r.end - r.start).num_minutes(), 45);

    let out = parse("编码 @time 1h30m", &c);
    let r = out.time.unwrap();
    assert_eq!((r.end - r.start).num_minutes(), 90);
}

#[test]
fn matrix_full_capture_line() {
    let c = ctx();
    let out = parse(
        "上线检查单 ＋网站改版 ＃ops ＃urgent 45m ＠明天 ！2027-01-05 @time 10:00-11:00",
        &c,
    );
    let expected = NoteDirectiveText {
        title: "上线检查单".into(),
        project: Some("网站改版".into()),
        tags: vec!["ops".into(), "urgent".into()],
        estimate_minutes: Some(45),
        date: Some(d(2026, 12, 27)),
        deadline: Some(d(2027, 1, 5)),
        time: Some(kejian_core::contracts::TimeRange {
            start: Utc.with_ymd_and_hms(2026, 12, 27, 2, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 12, 27, 3, 0, 0).unwrap(),
        }),
    };
    assert_eq!(out, expected);
}

#[test]
fn matrix_plain_text_has_no_directives() {
    let c = ctx();
    let out = parse("就是一段普通文字，没有指令", &c);
    assert_eq!(out.title, "就是一段普通文字，没有指令");
    assert_eq!(out, NoteDirectiveText {
        title: out.title.clone(),
        ..Default::default()
    });
}
