//! 国风游戏化激励引擎（品阶 / 修为 / 心力 / 青蚨 / 功课 / 雅赏 / 篆印徽章 / 离线目标规划）。
//!
//! 纯领域模块，零 IO；供 `kejian-core::backend`、`kejian-ai`、`kejian-server` 与 `kejian-ui` 共享。

use serde::{Deserialize, Serialize};

use crate::error::{KejianError, KejianResult};

/// 任务/功课难度（影响修为/青蚨收益与失守心力损耗）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskDifficulty {
    Trivial,
    Easy,
    #[default]
    Normal,
    Hard,
}

impl TaskDifficulty {
    pub const ALL: [Self; 4] = [Self::Trivial, Self::Easy, Self::Normal, Self::Hard];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Trivial => "trivial",
            Self::Easy => "easy",
            Self::Normal => "normal",
            Self::Hard => "hard",
        }
    }

    pub const fn label_zh(&self) -> &'static str {
        match self {
            Self::Trivial => "轻",
            Self::Easy => "易",
            Self::Normal => "常",
            Self::Hard => "艰",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trivial" | "轻" | "微" => Some(Self::Trivial),
            "easy" | "易" => Some(Self::Easy),
            "normal" | "medium" | "常" => Some(Self::Normal),
            "hard" | "艰" | "重" => Some(Self::Hard),
            _ => None,
        }
    }

    pub fn normalize(raw: Option<&str>) -> KejianResult<String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Normal.as_str().into()),
            Some(s) => Self::parse(s)
                .map(|d| d.as_str().into())
                .ok_or_else(|| {
                    KejianError::BadRequest(format!(
                        "invalid difficulty: {s} (expected trivial|easy|normal|hard)"
                    ))
                }),
        }
    }

    pub const fn multiplier(&self) -> (i32, i32, i32) {
        // (xp, coins, hp_penalty)
        match self {
            Self::Trivial => (4, 1, 2),
            Self::Easy => (8, 3, 3),
            Self::Normal => (14, 5, 5),
            Self::Hard => (24, 10, 8),
        }
    }
}

/// 功课/习惯方向类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HabitKind {
    #[default]
    Positive,
    Negative,
    Both,
}

impl HabitKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Both => "both",
        }
    }

    pub const fn label_zh(&self) -> &'static str {
        match self {
            Self::Positive => "修身·正向",
            Self::Negative => "戒律·避害",
            Self::Both => "双修·正负",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "positive" | "pos" | "+" => Some(Self::Positive),
            "negative" | "neg" | "-" => Some(Self::Negative),
            "both" | "±" | "+-" => Some(Self::Both),
            _ => None,
        }
    }

    pub fn normalize(raw: Option<&str>) -> KejianResult<String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Positive.as_str().into()),
            Some(s) => Self::parse(s)
                .map(|k| k.as_str().into())
                .ok_or_else(|| {
                    KejianError::BadRequest(format!(
                        "invalid habit kind: {s} (expected positive|negative|both)"
                    ))
                }),
        }
    }
}

/// 国风品阶定义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankInfo {
    pub title: &'static str,
    pub motto: &'static str,
    pub color_hex: u32,
}

/// 根据等级返回国风品阶称号、箴言与主题色。
pub const fn rank_for_level(level: i32) -> RankInfo {
    match level {
        i32::MIN..=2 => RankInfo {
            title: "初刻",
            motto: "千里之行，始于刻简",
            color_hex: 0x64748B,
        },
        3..=4 => RankInfo {
            title: "惜阴",
            motto: "寸阴是竞，不负朝夕",
            color_hex: 0x2F6F6D,
        },
        5..=7 => RankInfo {
            title: "勤简",
            motto: "日课有恒，简牍生辉",
            color_hex: 0x3B5BDB,
        },
        8..=11 => RankInfo {
            title: "执笔",
            motto: "落笔成章，张弛有度",
            color_hex: 0x7C3AED,
        },
        12..=17 => RankInfo {
            title: "明镜",
            motto: "心若明镜，事理通达",
            color_hex: 0xB45309,
        },
        18..=24 => RankInfo {
            title: "静笃",
            motto: "致虚极，守静笃",
            color_hex: 0xC2410C,
        },
        _ => RankInfo {
            title: "宗师",
            motto: "道法自然，从容自得",
            color_hex: 0xB91C1C,
        },
    }
}

/// 升至下一品阶所需修为（温和曲线，避免后期过肝）。
pub fn xp_for_next_level(level: i32) -> i32 {
    let lv = level.max(1);
    (60 + (lv - 1) * 28).min(500)
}

/// 完成任务所得 `(修为 XP, 青蚨 Coins)`。
pub fn reward_for_task(difficulty: TaskDifficulty) -> (i32, i32) {
    let (xp, coins, _) = difficulty.multiplier();
    (xp, coins)
}

/// 功课打卡数值变动 `(delta_xp, delta_hp, delta_coins)`。
pub fn delta_for_habit_checkin(
    difficulty: TaskDifficulty,
    direction: &str,
    forgiving_mode: bool,
) -> (i32, i32, i32) {
    let (xp, coins, hp_pen) = difficulty.multiplier();
    match direction {
        "pos" => (xp, 0, coins),
        "neg" => {
            let hp = if forgiving_mode { 0 } else { -hp_pen };
            (0, hp, 0)
        }
        _ => (0, 0, 0),
    }
}

/// 数值结算结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressOutcome {
    pub level: i32,
    pub xp: i32,
    pub hp: i32,
    pub coins: i32,
    pub leveled_up: i32,
    pub hp_reset: bool,
}

/// 应用修为、心力与青蚨变动：支持连续升级、升级回满心力并赏 15 青蚨、
/// 心力归零时温和退阶（最低 Lv.1）并恢复满心力。
pub fn apply_xp_and_hp(
    mut level: i32,
    mut xp: i32,
    mut hp: i32,
    max_hp: i32,
    mut coins: i32,
    delta_xp: i32,
    delta_hp: i32,
    delta_coins: i32,
) -> ProgressOutcome {
    let max_hp = max_hp.max(10);
    level = level.max(1);
    xp = (xp + delta_xp).max(0);
    hp = (hp + delta_hp).min(max_hp);
    coins = (coins + delta_coins).max(0);

    let mut leveled_up = 0;
    while xp >= xp_for_next_level(level) {
        xp -= xp_for_next_level(level);
        level += 1;
        leveled_up += 1;
        hp = max_hp;
        coins += 15;
    }

    let mut hp_reset = false;
    if hp <= 0 {
        hp_reset = true;
        hp = max_hp;
        xp = 0;
        if level > 1 {
            level -= 1;
        }
    }

    ProgressOutcome {
        level,
        xp,
        hp,
        coins,
        leveled_up,
        hp_reset,
    }
}

/// 累计专注时长每满 25 分钟结算一次修为与青蚨；返回 `(delta_xp, delta_coins, remaining_minutes)`。
pub fn reward_for_focus_minutes(prev_total_minutes: i32, added_minutes: i32) -> (i32, i32, i32) {
    let total = prev_total_minutes.max(0).saturating_add(added_minutes.max(0));
    let prev_blocks = prev_total_minutes.max(0) / 25;
    let new_blocks = total / 25;
    let earned_blocks = (new_blocks - prev_blocks).max(0);
    (earned_blocks * 15, earned_blocks * 6, total)
}

/// 国风篆印徽章。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealBadge {
    pub code: &'static str,
    pub name: &'static str,
    pub glyph: &'static str,
    pub condition: &'static str,
    pub unlocked: bool,
}

/// 根据当前修为与成就指标计算 6 枚篆印徽章解锁状态。
pub fn evaluate_seals(
    level: i32,
    best_streak: i32,
    total_focus_minutes: i32,
    total_redeemed: i32,
    total_positive_checkins: i32,
) -> Vec<SealBadge> {
    vec![
        SealBadge {
            code: "first_carve",
            name: "初刻之印",
            glyph: "初刻",
            condition: "完成首次功课或任务",
            unlocked: total_positive_checkins >= 1 || total_focus_minutes >= 25 || level >= 2,
        },
        SealBadge {
            code: "streak_7",
            name: "七日连简",
            glyph: "连简",
            condition: "任一功课连击达 7 天",
            unlocked: best_streak >= 7,
        },
        SealBadge {
            code: "streak_21",
            name: "廿一精进",
            glyph: "精进",
            condition: "任一功课连击达 21 天",
            unlocked: best_streak >= 21,
        },
        SealBadge {
            code: "focus_600",
            name: "专注十时",
            glyph: "静笃",
            condition: "累计专注时长达 10 小时",
            unlocked: total_focus_minutes >= 600,
        },
        SealBadge {
            code: "first_reward",
            name: "青蚨雅赏",
            glyph: "雅赏",
            condition: "在雅赏阁兑换任意奖励",
            unlocked: total_redeemed >= 1,
        },
        SealBadge {
            code: "rank_mirror",
            name: "明镜宗师",
            glyph: "明镜",
            condition: "品阶达到 12 级·明镜",
            unlocked: level >= 12,
        },
    ]
}

/// AI/离线生成的计划任务草稿。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedTaskDraft {
    pub title: String,
    pub recurrence_rule: Option<String>,
    pub difficulty: String,
    pub estimate_minutes: i32,
    #[serde(default = "default_true")]
    pub selected: bool,
}

/// AI/离线生成的功课草稿。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedHabitDraft {
    pub title: String,
    pub kind: String,
    pub cadence_rule: String,
    pub difficulty: String,
    #[serde(default = "default_true")]
    pub selected: bool,
}

/// AI/离线生成的雅赏奖励草稿。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedRewardDraft {
    pub title: String,
    pub description: String,
    pub cost_coins: i32,
    #[serde(default = "default_true")]
    pub selected: bool,
}

fn default_true() -> bool {
    true
}

/// 完整的游戏化目标/习惯规划草案（可由离线模板生成，也可由 LLM `plan_gamified_goals` 输出）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GamifiedPlanDraft {
    pub summary: String,
    pub tasks: Vec<PlannedTaskDraft>,
    pub habits: Vec<PlannedHabitDraft>,
    pub rewards: Vec<PlannedRewardDraft>,
}

/// 离线国风智能方案生成器：无 LLM API Key 时即可根据中文目标关键词给出可直接勾选落库的方案。
pub fn generate_local_gamified_plan(goal_raw: &str) -> GamifiedPlanDraft {
    let goal = goal_raw.trim();
    let lower = goal.to_lowercase();
    let topic = if goal.is_empty() {
        "日课精进".to_string()
    } else {
        goal.chars().take(18).collect()
    };

    let is_study = contains_any(&lower, &["rust", "编程", "学习", "阅读", "读书", "考", "英语", "算法", "写作", "研读", "研习", "课程", "异步"]);
    let is_fitness = contains_any(&lower, &["运动", "跑", "健身", "减脂", "锻炼", "体能", "体重", "拉伸", "步数", "早起", "早睡", "作息"]);
    let is_project = contains_any(&lower, &["发布", "上线", "交付", "开发", "项目", "作品", "产品", "设计", "创业", "代码"]);

    let (summary, tasks, habits, rewards) = if is_study && is_fitness {
        (
            format!("兼顾「{topic}」之修学与养身：工作日深学、每日强身、周末复盘。"),
            vec![
                PlannedTaskDraft {
                    title: format!("深学拆解：{topic} 核心模块"),
                    recurrence_rule: Some("weekdays".into()),
                    difficulty: "normal".into(),
                    estimate_minutes: 45,
                    selected: true,
                },
                PlannedTaskDraft {
                    title: "每周学习复盘与错题整理".into(),
                    recurrence_rule: Some("weekly:7".into()),
                    difficulty: "easy".into(),
                    estimate_minutes: 30,
                    selected: true,
                },
            ],
            vec![
                PlannedHabitDraft {
                    title: "专注研读 25 分钟并记简注".into(),
                    kind: "positive".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "有氧/拉伸 20 分钟".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "熬夜刷屏超过 23:30".into(),
                    kind: "negative".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
            ],
            vec![
                PlannedRewardDraft {
                    title: "茗茶小憩半时辰".into(),
                    description: "泡一壶好茶，安心放空或听轻音乐 30 分钟".into(),
                    cost_coins: 20,
                    selected: true,
                },
                PlannedRewardDraft {
                    title: "心仪好书 / 装备基金".into(),
                    description: "为连击达成记一笔小额自赏预算".into(),
                    cost_coins: 65,
                    selected: true,
                },
            ],
        )
    } else if is_fitness {
        (
            format!("围绕「{topic}」建立轻阻力体魄日课，注重连续性而非单次透支。"),
            vec![
                PlannedTaskDraft {
                    title: format!("本周体能计划：{topic}"),
                    recurrence_rule: Some("weekly:1".into()),
                    difficulty: "easy".into(),
                    estimate_minutes: 20,
                    selected: true,
                },
                PlannedTaskDraft {
                    title: "核心/力量训练一节".into(),
                    recurrence_rule: Some("weekly:1,3,5".into()),
                    difficulty: "hard".into(),
                    estimate_minutes: 40,
                    selected: true,
                },
            ],
            vec![
                PlannedHabitDraft {
                    title: "晨间饮温水并伸展 5 分钟".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "trivial".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "快走/慢跑达成当日微目标".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "久坐超 90 分钟未起身".into(),
                    kind: "negative".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
            ],
            vec![
                PlannedRewardDraft {
                    title: "舒适足浴或按摩一刻".into(),
                    description: "练后松弛筋骨，舒缓疲劳".into(),
                    cost_coins: 25,
                    selected: true,
                },
                PlannedRewardDraft {
                    title: "周末大餐豁免券".into(),
                    description: "连续守律后的畅享之赏".into(),
                    cost_coins: 55,
                    selected: true,
                },
            ],
        )
    } else if is_study {
        (
            format!("以「{topic}」为纲，切分为每日可完成的微课与每周输出复盘。"),
            vec![
                PlannedTaskDraft {
                    title: format!("研习笔记：{topic} 章节精要"),
                    recurrence_rule: Some("weekdays".into()),
                    difficulty: "normal".into(),
                    estimate_minutes: 45,
                    selected: true,
                },
                PlannedTaskDraft {
                    title: "周末输出一篇实践小结".into(),
                    recurrence_rule: Some("weekly:6".into()),
                    difficulty: "hard".into(),
                    estimate_minutes: 60,
                    selected: true,
                },
            ],
            vec![
                PlannedHabitDraft {
                    title: "完成一轮番茄深学并写三行总结".into(),
                    kind: "positive".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "复习昨日卡片/要点 10 分钟".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "学习中途无故切走刷短视频".into(),
                    kind: "negative".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
            ],
            vec![
                PlannedRewardDraft {
                    title: "手冲咖啡/好茶一杯".into(),
                    description: "结束今日深学后的仪式感小赏".into(),
                    cost_coins: 20,
                    selected: true,
                },
                PlannedRewardDraft {
                    title: "电影/游戏畅玩一小时".into(),
                    description: "无愧于心的沉浸娱乐时间".into(),
                    cost_coins: 45,
                    selected: true,
                },
            ],
        )
    } else if is_project {
        (
            format!("以交付导向拆解「{topic}」：每日推进最小可用成果，每周清理阻塞。"),
            vec![
                PlannedTaskDraft {
                    title: format!("每日核心推进：{topic}"),
                    recurrence_rule: Some("weekdays".into()),
                    difficulty: "hard".into(),
                    estimate_minutes: 60,
                    selected: true,
                },
                PlannedTaskDraft {
                    title: "周五进度盘点与下周排班".into(),
                    recurrence_rule: Some("weekly:5".into()),
                    difficulty: "normal".into(),
                    estimate_minutes: 25,
                    selected: true,
                },
            ],
            vec![
                PlannedHabitDraft {
                    title: "晨间选定今日唯一必做任务".into(),
                    kind: "positive".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "收工前提交改动并清理收件箱".into(),
                    kind: "positive".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "未先排期便陷入琐事杂务".into(),
                    kind: "negative".into(),
                    cadence_rule: "weekdays".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
            ],
            vec![
                PlannedRewardDraft {
                    title: "午后漫步 20 分钟".into(),
                    description: "离开屏幕让思绪清澄".into(),
                    cost_coins: 18,
                    selected: true,
                },
                PlannedRewardDraft {
                    title: "阶段里程碑庆功小礼".into(),
                    description: "达成一周连击后犒劳自己".into(),
                    cost_coins: 60,
                    selected: true,
                },
            ],
        )
    } else {
        (
            format!("围绕「{topic}」建立张弛有度的国风日课与青蚨雅赏循环。"),
            vec![
                PlannedTaskDraft {
                    title: format!("推进核心事项：{topic}"),
                    recurrence_rule: Some("weekdays".into()),
                    difficulty: "normal".into(),
                    estimate_minutes: 45,
                    selected: true,
                },
                PlannedTaskDraft {
                    title: "每周复盘与清简整理".into(),
                    recurrence_rule: Some("weekly:7".into()),
                    difficulty: "easy".into(),
                    estimate_minutes: 25,
                    selected: true,
                },
            ],
            vec![
                PlannedHabitDraft {
                    title: format!("日课打卡：{topic}"),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "normal".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "晚间简记三行收获".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
                PlannedHabitDraft {
                    title: "临睡前分心耗神".into(),
                    kind: "negative".into(),
                    cadence_rule: "daily".into(),
                    difficulty: "easy".into(),
                    selected: true,
                },
            ],
            vec![
                PlannedRewardDraft {
                    title: "静茗一刻".into(),
                    description: "泡一杯茶，歇息 20 分钟".into(),
                    cost_coins: 20,
                    selected: true,
                },
                PlannedRewardDraft {
                    title: "自选雅赏一份".into(),
                    description: "用攒下的青蚨换一件小确幸".into(),
                    cost_coins: 50,
                    selected: true,
                },
            ],
        )
    };

    GamifiedPlanDraft {
        summary,
        tasks,
        habits,
        rewards,
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_and_level_up_curve() {
        assert_eq!(rank_for_level(1).title, "初刻");
        assert_eq!(rank_for_level(5).title, "勤简");
        assert_eq!(rank_for_level(12).title, "明镜");
        assert_eq!(rank_for_level(30).title, "宗师");

        let up = apply_xp_and_hp(1, 50, 30, 50, 10, 100, 0, 5);
        assert!(up.leveled_up >= 1);
        assert_eq!(up.hp, 50);
        assert!(up.coins >= 30);

        // 心力归零温和退阶，最低保留 Lv.1
        let drop = apply_xp_and_hp(2, 40, 5, 50, 10, 0, -10, 0);
        assert!(drop.hp_reset);
        assert_eq!(drop.level, 1);
        assert_eq!(drop.hp, 50);

        let floor = apply_xp_and_hp(1, 10, 2, 50, 0, 0, -5, 0);
        assert!(floor.hp_reset);
        assert_eq!(floor.level, 1);
        assert_eq!(floor.hp, 50);
    }

    #[test]
    fn focus_25m_rewards_and_forgiving_mode() {
        assert_eq!(reward_for_focus_minutes(0, 24), (0, 0, 24));
        assert_eq!(reward_for_focus_minutes(24, 2), (15, 6, 26));
        assert_eq!(reward_for_focus_minutes(26, 50), (30, 12, 76));

        let normal_neg = delta_for_habit_checkin(TaskDifficulty::Hard, "neg", false);
        assert_eq!(normal_neg, (0, -8, 0));
        let forgiving_neg = delta_for_habit_checkin(TaskDifficulty::Hard, "neg", true);
        assert_eq!(forgiving_neg, (0, 0, 0));
    }

    #[test]
    fn seals_and_local_planner_work() {
        let seals = evaluate_seals(12, 21, 600, 1, 10);
        assert_eq!(seals.len(), 6);
        assert!(seals.iter().all(|s| s.unlocked));

        let plan = generate_local_gamified_plan("三个月掌握 Rust 异步并保持每天运动");
        assert!(!plan.tasks.is_empty());
        assert!(plan.habits.len() >= 2);
        assert!(!plan.rewards.is_empty());
        assert!(plan.summary.contains("修学") || plan.summary.contains("养身"));
    }
}
