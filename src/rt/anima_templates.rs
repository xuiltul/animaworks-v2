//! Embedded v1 Anima create templates (anima templates, role assets, bootstrap).

//! Generated from the exact v1 files copied under `assets/v1/`.

#[derive(Clone, Copy)]
pub struct TemplateFile {
    pub path: &'static str,
    pub content: &'static str,
}

static JA__BLANK: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/_blank/permissions.json"),
    },
    TemplateFile {
        path: "skills/newstaff/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/_blank/skills/newstaff/SKILL.md"
        ),
    },
    TemplateFile {
        path: "skills/worker_management/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/_blank/skills/worker_management/SKILL.md"
        ),
    },
];

static JA_DEV_ENGINEER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-engineer/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-engineer/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-engineer/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-engineer/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-engineer/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-engineer/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-engineer/status.json"
        ),
    },
];

static JA_DEV_LEAD: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-lead/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-lead/status.json"),
    },
];

static JA_DEV_RESEARCHER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-researcher/AGENTS.md"
        ),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-researcher/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-researcher/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-researcher/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/dev-researcher/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-researcher/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/dev-researcher/status.json"
        ),
    },
];

static JA_LIBRARIAN: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ja/anima_templates/librarian/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/ja/anima_templates/librarian/status.json"),
    },
];

static EN__BLANK: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!("../../assets/v1/locales/en/anima_templates/_blank/permissions.json"),
    },
    TemplateFile {
        path: "skills/newstaff/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/_blank/skills/newstaff/SKILL.md"
        ),
    },
    TemplateFile {
        path: "skills/worker_management/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/_blank/skills/worker_management/SKILL.md"
        ),
    },
];

static EN_DEV_ENGINEER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-engineer/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-engineer/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-engineer/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-engineer/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-engineer/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-engineer/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-engineer/status.json"
        ),
    },
];

static EN_DEV_LEAD: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-lead/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-lead/status.json"),
    },
];

static EN_DEV_RESEARCHER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-researcher/AGENTS.md"
        ),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-researcher/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-researcher/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-researcher/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/dev-researcher/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-researcher/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/dev-researcher/status.json"
        ),
    },
];

static EN_LIBRARIAN: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/en/anima_templates/librarian/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/en/anima_templates/librarian/status.json"),
    },
];

static KO__BLANK: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/_blank/permissions.json"),
    },
    TemplateFile {
        path: "skills/newstaff/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/_blank/skills/newstaff/SKILL.md"
        ),
    },
    TemplateFile {
        path: "skills/worker_management/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/_blank/skills/worker_management/SKILL.md"
        ),
    },
];

static KO_DEV_ENGINEER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-engineer/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-engineer/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-engineer/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-engineer/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-engineer/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-engineer/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-engineer/status.json"
        ),
    },
];

static KO_DEV_LEAD: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-lead/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-lead/status.json"),
    },
];

static KO_DEV_RESEARCHER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-researcher/AGENTS.md"
        ),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-researcher/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-researcher/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-researcher/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/dev-researcher/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-researcher/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/dev-researcher/status.json"
        ),
    },
];

static KO_LIBRARIAN: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/ko/anima_templates/librarian/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/ko/anima_templates/librarian/status.json"),
    },
];

static ZH__BLANK: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/_blank/permissions.json"),
    },
    TemplateFile {
        path: "skills/newstaff/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/_blank/skills/newstaff/SKILL.md"
        ),
    },
    TemplateFile {
        path: "skills/worker_management/SKILL.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/_blank/skills/worker_management/SKILL.md"
        ),
    },
];

static ZH_DEV_ENGINEER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-engineer/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-engineer/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-engineer/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-engineer/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-engineer/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-engineer/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-engineer/status.json"
        ),
    },
];

static ZH_DEV_LEAD: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-lead/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-lead/status.json"),
    },
];

static ZH_DEV_RESEARCHER: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-researcher/AGENTS.md"
        ),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-researcher/HEARTBEAT.md"
        ),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-researcher/IDENTITY.md"
        ),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-researcher/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/dev-researcher/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-researcher/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/dev-researcher/status.json"
        ),
    },
];

static ZH_LIBRARIAN: &[TemplateFile] = &[
    TemplateFile {
        path: "AGENTS.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/AGENTS.md"),
    },
    TemplateFile {
        path: "HEARTBEAT.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/HEARTBEAT.md"),
    },
    TemplateFile {
        path: "IDENTITY.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/IDENTITY.md"),
    },
    TemplateFile {
        path: "SOUL.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/SOUL.md"),
    },
    TemplateFile {
        path: "cron.md",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/cron.md"),
    },
    TemplateFile {
        path: "permissions.json",
        content: include_str!(
            "../../assets/v1/locales/zh/anima_templates/librarian/permissions.json"
        ),
    },
    TemplateFile {
        path: "status.json",
        content: include_str!("../../assets/v1/locales/zh/anima_templates/librarian/status.json"),
    },
];

pub fn template_files(locale: &str, template: &str) -> Option<&'static [TemplateFile]> {
    match (resolve_locale(locale), template) {
        ("ja", "_blank") => Some(JA__BLANK),
        ("ja", "dev-engineer") => Some(JA_DEV_ENGINEER),
        ("ja", "dev-lead") => Some(JA_DEV_LEAD),
        ("ja", "dev-researcher") => Some(JA_DEV_RESEARCHER),
        ("ja", "librarian") => Some(JA_LIBRARIAN),
        ("en", "_blank") => Some(EN__BLANK),
        ("en", "dev-engineer") => Some(EN_DEV_ENGINEER),
        ("en", "dev-lead") => Some(EN_DEV_LEAD),
        ("en", "dev-researcher") => Some(EN_DEV_RESEARCHER),
        ("en", "librarian") => Some(EN_LIBRARIAN),
        ("ko", "_blank") => Some(KO__BLANK),
        ("ko", "dev-engineer") => Some(KO_DEV_ENGINEER),
        ("ko", "dev-lead") => Some(KO_DEV_LEAD),
        ("ko", "dev-researcher") => Some(KO_DEV_RESEARCHER),
        ("ko", "librarian") => Some(KO_LIBRARIAN),
        ("zh", "_blank") => Some(ZH__BLANK),
        ("zh", "dev-engineer") => Some(ZH_DEV_ENGINEER),
        ("zh", "dev-lead") => Some(ZH_DEV_LEAD),
        ("zh", "dev-researcher") => Some(ZH_DEV_RESEARCHER),
        ("zh", "librarian") => Some(ZH_LIBRARIAN),
        _ => None,
    }
}

pub fn bootstrap_template(locale: &str) -> &'static str {
    match resolve_locale(locale) {
        "ja" => include_str!("../../assets/v1/locales/ja/BOOTSTRAP.md"),
        "en" => include_str!("../../assets/v1/locales/en/BOOTSTRAP.md"),
        "ko" => include_str!("../../assets/v1/locales/ko/BOOTSTRAP.md"),
        "zh" => include_str!("../../assets/v1/locales/zh/BOOTSTRAP.md"),
        _ => unreachable!(),
    }
}

static ROLE_ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "ja",
        "engineer",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/engineer/permissions.json"),
    ),
    (
        "ja",
        "engineer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/engineer/specialty_prompt.md"),
    ),
    (
        "ja",
        "general",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/general/permissions.json"),
    ),
    (
        "ja",
        "general",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/general/specialty_prompt.md"),
    ),
    (
        "ja",
        "manager",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/manager/permissions.json"),
    ),
    (
        "ja",
        "manager",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/manager/specialty_prompt.md"),
    ),
    (
        "ja",
        "ops",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/ops/permissions.json"),
    ),
    (
        "ja",
        "ops",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/ops/specialty_prompt.md"),
    ),
    (
        "ja",
        "researcher",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/researcher/permissions.json"),
    ),
    (
        "ja",
        "researcher",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/researcher/specialty_prompt.md"),
    ),
    (
        "ja",
        "writer",
        "permissions.json",
        include_str!("../../assets/v1/locales/ja/roles/writer/permissions.json"),
    ),
    (
        "ja",
        "writer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ja/roles/writer/specialty_prompt.md"),
    ),
    (
        "en",
        "engineer",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/engineer/permissions.json"),
    ),
    (
        "en",
        "engineer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/engineer/specialty_prompt.md"),
    ),
    (
        "en",
        "general",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/general/permissions.json"),
    ),
    (
        "en",
        "general",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/general/specialty_prompt.md"),
    ),
    (
        "en",
        "manager",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/manager/permissions.json"),
    ),
    (
        "en",
        "manager",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/manager/specialty_prompt.md"),
    ),
    (
        "en",
        "ops",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/ops/permissions.json"),
    ),
    (
        "en",
        "ops",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/ops/specialty_prompt.md"),
    ),
    (
        "en",
        "researcher",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/researcher/permissions.json"),
    ),
    (
        "en",
        "researcher",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/researcher/specialty_prompt.md"),
    ),
    (
        "en",
        "writer",
        "permissions.json",
        include_str!("../../assets/v1/locales/en/roles/writer/permissions.json"),
    ),
    (
        "en",
        "writer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/en/roles/writer/specialty_prompt.md"),
    ),
    (
        "ko",
        "engineer",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/engineer/permissions.json"),
    ),
    (
        "ko",
        "engineer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/engineer/specialty_prompt.md"),
    ),
    (
        "ko",
        "general",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/general/permissions.json"),
    ),
    (
        "ko",
        "general",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/general/specialty_prompt.md"),
    ),
    (
        "ko",
        "manager",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/manager/permissions.json"),
    ),
    (
        "ko",
        "manager",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/manager/specialty_prompt.md"),
    ),
    (
        "ko",
        "ops",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/ops/permissions.json"),
    ),
    (
        "ko",
        "ops",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/ops/specialty_prompt.md"),
    ),
    (
        "ko",
        "researcher",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/researcher/permissions.json"),
    ),
    (
        "ko",
        "researcher",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/researcher/specialty_prompt.md"),
    ),
    (
        "ko",
        "writer",
        "permissions.json",
        include_str!("../../assets/v1/locales/ko/roles/writer/permissions.json"),
    ),
    (
        "ko",
        "writer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/ko/roles/writer/specialty_prompt.md"),
    ),
    (
        "zh",
        "engineer",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/engineer/permissions.json"),
    ),
    (
        "zh",
        "engineer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/engineer/specialty_prompt.md"),
    ),
    (
        "zh",
        "general",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/general/permissions.json"),
    ),
    (
        "zh",
        "general",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/general/specialty_prompt.md"),
    ),
    (
        "zh",
        "manager",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/manager/permissions.json"),
    ),
    (
        "zh",
        "manager",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/manager/specialty_prompt.md"),
    ),
    (
        "zh",
        "ops",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/ops/permissions.json"),
    ),
    (
        "zh",
        "ops",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/ops/specialty_prompt.md"),
    ),
    (
        "zh",
        "researcher",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/researcher/permissions.json"),
    ),
    (
        "zh",
        "researcher",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/researcher/specialty_prompt.md"),
    ),
    (
        "zh",
        "writer",
        "permissions.json",
        include_str!("../../assets/v1/locales/zh/roles/writer/permissions.json"),
    ),
    (
        "zh",
        "writer",
        "specialty_prompt.md",
        include_str!("../../assets/v1/locales/zh/roles/writer/specialty_prompt.md"),
    ),
];

pub fn role_asset(locale: &str, role: &str, file: &str) -> Option<&'static str> {
    let locale = resolve_locale(locale);
    ROLE_ASSETS
        .iter()
        .find(|(l, r, f, _)| *l == locale && *r == role && *f == file)
        .map(|(_, _, _, content)| *content)
}

pub fn role_defaults(role: &str) -> Option<&'static str> {
    match role {
        "engineer" => Some(include_str!("../../assets/v1/roles/engineer/defaults.json")),
        "general" => Some(include_str!("../../assets/v1/roles/general/defaults.json")),
        "manager" => Some(include_str!("../../assets/v1/roles/manager/defaults.json")),
        "ops" => Some(include_str!("../../assets/v1/roles/ops/defaults.json")),
        "researcher" => Some(include_str!(
            "../../assets/v1/roles/researcher/defaults.json"
        )),
        "writer" => Some(include_str!("../../assets/v1/roles/writer/defaults.json")),
        _ => None,
    }
}

pub fn resolve_locale(locale: &str) -> &'static str {
    let primary = locale
        .trim()
        .replace('_', "-")
        .split('-')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if primary.is_empty() {
        return "ja";
    }
    match primary.as_str() {
        "ja" => "ja",
        "en" => "en",
        "ko" => "ko",
        "zh" => "zh",
        _ => "en",
    }
}
