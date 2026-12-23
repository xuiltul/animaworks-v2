//! Provider-specific emotion instructions shared by voice prompt builders.
//! Port of v1 `core/voice/emotion_style.py`.

pub type EmotionStyle = &'static str;
pub type VoiceChannel = &'static str;

pub const EMOJI: EmotionStyle = "emoji";
pub const AUDIO_TAGS: EmotionStyle = "audio_tags";
pub const NONE: EmotionStyle = "none";
pub const WEB: VoiceChannel = "web";
pub const PHONE: VoiceChannel = "phone";

// Engines that read English words themselves: katakana readings in brackets only get in the way.
const READS_LATIN: &[&str] = &["elevenlabs", "gemini"];

/// True when the TTS reads alphabetic words (product names, English) as written.
pub fn reads_latin(provider: Option<&str>) -> bool {
    let normalized = provider.unwrap_or("").trim().to_lowercase();
    READS_LATIN.iter().any(|p| *p == normalized)
}

/// Select the emotion syntax understood by a TTS provider.
pub fn emotion_style_for(provider: Option<&str>) -> EmotionStyle {
    let normalized = provider.unwrap_or("").trim().to_lowercase();
    if normalized == "irodori" {
        "emoji"
    } else if normalized == "gemini" {
        "audio_tags"
    } else {
        "none"
    }
}

const VOICE_FRONT_EMOJI_INSTRUCTION: &str = concat!(
    "- Always include emotion-conveying emojis in every reply; they are fed to the TTS engine and markedly improve ",
    "its emotional accuracy. Use ONLY emojis the TTS understands as style cues: ",
    "😊😆🫶😌🤭😏😎🤔😲😮😟😠🙄😪🥱😖😰😱😭🥺🫣🙏💪💥🥴 ",
    "⏸️🐢⏩👂📢📖😮‍💨👌🤧. Others (😃😀😅❤️✨ etc.) garble the reading. ",
    "One emoji barely registers — put 2-3 of the same emoji at the START of a short sentence to convey emotion.\n"
);
const VOICE_FRONT_AUDIO_TAG_INSTRUCTION: &str = concat!(
    "- Do not use emojis. When emotion needs to be conveyed, insert a sparingly used audio tag in the sentence, ",
    "such as [giggles], [laughs], [sighs], [whispers], or [excited].\n"
);
const VOICE_FRONT_NO_EMOTION_MARKUP_INSTRUCTION: &str = "- Do not use emojis or audio tags.\n";

/// Return the English voice-front rule for the selected emotion syntax.
pub fn front_prompt_emotion_instruction(emotion_style: EmotionStyle) -> &'static str {
    if emotion_style == "emoji" {
        VOICE_FRONT_EMOJI_INSTRUCTION
    } else if emotion_style == "audio_tags" {
        VOICE_FRONT_AUDIO_TAG_INSTRUCTION
    } else {
        VOICE_FRONT_NO_EMOTION_MARKUP_INSTRUCTION
    }
}

const VOICE_MODE_PREFIX: &str =
    "\n\n[voice-mode: 音声会話です。感情が伝わる話し言葉で200文字以内で簡潔に回答してください。";
const VOICE_MODE_EMOJI_INSTRUCTION: &str = concat!(
    "感情を表す絵文字を必ず入れてください（TTSの感情表現の精度が上がります）。",
    "絵文字はTTSが演技指示として解釈する次の中から選ぶこと: ",
    "😊😆🫶😌🤭😏😎🤔😲😮😟😠🙄😪🥱😖😰😱😭🥺🫣🙏💪💥⏸️🐢⏩👂📢📖。",
    "これ以外（😃😀😅❤️✨等）は読みを乱すので使わない。",
    "感情を乗せたい短い文の先頭に同じ絵文字を2〜3個重ねると効果的です。"
);
const VOICE_MODE_AUDIO_TAG_INSTRUCTION: &str = concat!(
    "絵文字は使わず、感情表現が必要なときだけ [giggles] [laughs] [sighs] [whispers] [excited] ",
    "などの音声タグを文中に入れてください。多用しないでください。"
);
const VOICE_MODE_NO_EMOTION_MARKUP_INSTRUCTION: &str = "絵文字・音声タグは使わないでください。";
const VOICE_MODE_NUMBERS: &str =
    "大きい数字・年号は読み上げられる形（「三千八百億」等）で書いてください。";
const VOICE_MODE_READINGS: &str = concat!(
    "アルファベット表記の語（英単語・略語・製品名・サービス名・人名・コマンド名など）は",
    "例外なく直後に全角丸括弧でカタカナの読みを付けてください: ",
    "GitHub（ギットハブ）、API（エーピーアイ）、PR（ピーアール）、Claude Code（クロードコード）。",
    "読みは音声にだけ使われ字幕には出ません。"
);
const VOICE_MODE_PLAIN_LATIN: &str = "英単語・製品名・サービス名（Slack、GitHub など）は英字のままそのまま書いてください。カタカナの読みや括弧は付けないでください（読み上げはそのまま読めます）。";
const VOICE_MODE_SUFFIX: &str = concat!(
    "Markdown記法（見出し・太字・リスト・コードブロック等）は使わないでください。",
    "調査・実装・資料作成など時間のかかる依頼はその場で実行せず、自分宛てにタスクを作成して、",
    "『タスクに積んでやっておきますね』のように短く返答してください。",
    "毎応答の最後の行に必ず感情タグを1つ付けてください:",
    " <!-- emotion: {\"emotion\": \"<感情名>\"} -->",
    "（感情名: neutral/smile/laugh/troubled/surprised/thinking/embarrassed。neutral以外を優先）]"
);
const PHONE_MODE_PREFIX: &str = concat!(
    "\n\n[phone-mode: これは電話越しの音声認識結果です。誤認識があり得るため、意味が曖昧なら聞き返してください。",
    "電話で読み上げるので、話し言葉で150文字以内にしてください。Markdown・URLは使わないでください。",
    "英字の語は直後に全角括弧でカタカナの読みを付けてください。"
);
const PHONE_MODE_AUDIO_TAG_INSTRUCTION: &str = concat!(
    "絵文字は使わず、感情表現には [giggles] [laughs] [sighs] [whispers] [excited] などの音声タグを",
    "必要なときだけ文中に入れてください。多用しないでください。"
);
const PHONE_MODE_SUFFIX: &str = concat!(
    "時間のかかる依頼はその場で実行せず、自分宛てにタスクを作り、『タスクに積んでやっておきますね』と短く返してください。",
    "送金・削除・本番反映・外部への送信は、内容を復唱して『はい』と確認を取ってから着手してください。",
    "送金と削除は電話だけでは実行せず、Slackでの確認を求めてください。",
    "最後の行に既存どおり感情タグ <!-- emotion: {\"emotion\": \"...\"} --> を付けてもかまいません。]"
);

fn emotion_instruction(emotion_style: EmotionStyle, channel: VoiceChannel) -> &'static str {
    if emotion_style == "emoji" {
        VOICE_MODE_EMOJI_INSTRUCTION
    } else if emotion_style == "audio_tags" {
        if channel == "phone" {
            PHONE_MODE_AUDIO_TAG_INSTRUCTION
        } else {
            VOICE_MODE_AUDIO_TAG_INSTRUCTION
        }
    } else {
        VOICE_MODE_NO_EMOTION_MARKUP_INSTRUCTION
    }
}

/// Build the Japanese voice-mode instruction for web or phone conversations.
pub fn voice_mode_suffix(
    channel: VoiceChannel,
    emotion_style: EmotionStyle,
    latin_ok: bool,
) -> String {
    let instruction = emotion_instruction(emotion_style, channel);
    if channel == "phone" {
        let mut prefix = PHONE_MODE_PREFIX.to_string();
        if latin_ok {
            prefix = prefix.replace(
                "英字の語は直後に全角括弧でカタカナの読みを付けてください。",
                VOICE_MODE_PLAIN_LATIN,
            );
        }
        return format!("{prefix}{instruction}{PHONE_MODE_SUFFIX}");
    }
    let readings = if latin_ok {
        VOICE_MODE_PLAIN_LATIN
    } else {
        VOICE_MODE_READINGS
    };
    format!("{VOICE_MODE_PREFIX}{instruction}{VOICE_MODE_NUMBERS}{readings}{VOICE_MODE_SUFFIX}")
}
