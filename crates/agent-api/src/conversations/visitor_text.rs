//! The fixed sentences a visitor reads around a block and a handover, in every language the web chat has (#314).
//!
//! - Each says only what is true: a block creates no handover, so it promises no follow-up; a handover names a time
//!   only when the caller worked one out from the job's opening hours ([`super::handover::notice_of_item`]).
//! - The language is the turn's reply locale ([`crate::knowledge::kinds::reply_locale`]): the visitor's message
//!   language when the job serves it (the message's own words or script first, then the B6 answer), else the session locale
//!   ([`super::state::locale`]); an unknown or absent one reads English.
//! - A text the tenant wrote itself (a gate question's `customer_reply`) always wins over these.
use crate::handover::hours::{OutOfHours, out_of_hours_text};

/// The languages of the web chat widget (`SUPPORTED` in `channels/webchat_widget.js`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Nl,
    Pl,
    Fr,
    Es,
    De,
    Ar,
    He,
    Zh,
    Ru,
}

/// Every language, for the tests that hold each text to the same rules.
pub const LANGS: [Lang; 10] = [
    Lang::En,
    Lang::Nl,
    Lang::Pl,
    Lang::Fr,
    Lang::Es,
    Lang::De,
    Lang::Ar,
    Lang::He,
    Lang::Zh,
    Lang::Ru,
];

impl Lang {
    /// The language of a locale tag (`nl`, `nl-NL`, `zh_Hant`); English for anything else.
    pub fn of(locale: Option<&str>) -> Lang {
        let tag = locale.unwrap_or_default().trim().to_ascii_lowercase();
        match tag.split(['-', '_']).next().unwrap_or_default() {
            "nl" => Lang::Nl,
            "pl" => Lang::Pl,
            "fr" => Lang::Fr,
            "es" => Lang::Es,
            "de" => Lang::De,
            "ar" => Lang::Ar,
            "he" | "iw" => Lang::He,
            "zh" => Lang::Zh,
            "ru" => Lang::Ru,
            _ => Lang::En,
        }
    }
}

/// A request gate blocked the message. No handover exists, so nothing is promised.
pub fn blocked(lang: Lang) -> &'static str {
    match lang {
        Lang::En => {
            "I can't help with that here. Please rephrase your question, or ask for a colleague."
        }
        Lang::Nl => {
            "Daar kan ik hier niet mee helpen. Stel je vraag anders, of vraag naar een collega."
        }
        Lang::Pl => {
            "Nie mogę w tym tutaj pomóc. Zadaj pytanie inaczej albo poproś o kontakt z pracownikiem."
        }
        Lang::Fr => {
            "Je ne peux pas vous aider sur ce point ici. Reformulez votre question ou demandez à parler à un collègue."
        }
        Lang::Es => {
            "No puedo ayudarte con eso aquí. Reformula tu pregunta o pide hablar con un compañero."
        }
        Lang::De => {
            "Dabei kann ich hier nicht helfen. Formuliere deine Frage anders oder frage nach einem Kollegen."
        }
        Lang::Ar => "لا يمكنني المساعدة في ذلك هنا. أعد صياغة سؤالك أو اطلب التحدث إلى أحد الزملاء.",
        Lang::He => "אני לא יכול לעזור בזה כאן. אפשר לנסח את השאלה אחרת או לבקש לדבר עם נציג.",
        Lang::Zh => "这个问题我在这里无法提供帮助。请换一种方式提问，或要求与同事交谈。",
        Lang::Ru => {
            "Здесь я не могу с этим помочь. Переформулируйте вопрос или попросите связать вас с коллегой."
        }
    }
}

/// The conversation is with a colleague now; no time is named.
pub fn handed_over(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "I've passed this conversation to a colleague, who will reply here.",
        Lang::Nl => "Ik heb dit gesprek doorgegeven aan een collega, die hier antwoordt.",
        Lang::Pl => "Przekazałem tę rozmowę pracownikowi, który odpowie tutaj.",
        Lang::Fr => "J'ai transmis cette conversation à un collègue, qui vous répondra ici.",
        Lang::Es => "He pasado esta conversación a un compañero, que te responderá aquí.",
        Lang::De => "Ich habe dieses Gespräch an einen Kollegen weitergegeben, der hier antwortet.",
        Lang::Ar => "لقد حوّلت هذه المحادثة إلى أحد الزملاء، وسيرد عليك هنا.",
        Lang::He => "העברתי את השיחה לנציג, שישיב לך כאן.",
        Lang::Zh => "我已将此对话转给同事，同事会在这里回复您。",
        Lang::Ru => "Я передал этот разговор коллеге, ответ придёт сюда.",
    }
}

/// [`handed_over`] with the reply time the opening hours allow.
pub fn handed_over_within(lang: Lang, minutes: u32) -> String {
    let m = minutes;
    match lang {
        Lang::En => format!(
            "I've passed this conversation to a colleague. Expect a reply within about {m} minutes."
        ),
        Lang::Nl => format!(
            "Ik heb dit gesprek doorgegeven aan een collega. Je krijgt binnen ongeveer {m} minuten antwoord."
        ),
        Lang::Pl => format!(
            "Przekazałem tę rozmowę pracownikowi. Odpowiedź powinna przyjść w ciągu około {m} min."
        ),
        Lang::Fr => format!(
            "J'ai transmis cette conversation à un collègue. Vous aurez une réponse sous environ {m} minutes."
        ),
        Lang::Es => format!(
            "He pasado esta conversación a un compañero. Tendrás respuesta en unos {m} minutos."
        ),
        Lang::De => format!(
            "Ich habe dieses Gespräch an einen Kollegen weitergegeben. Du bekommst in etwa {m} Minuten eine Antwort."
        ),
        Lang::Ar => {
            format!("لقد حوّلت هذه المحادثة إلى أحد الزملاء. من المتوقع الرد خلال نحو {m} دقيقة.")
        }
        Lang::He => format!("העברתי את השיחה לנציג. תשובה צפויה תוך כ-{m} דקות."),
        Lang::Zh => format!("我已将此对话转给同事，预计约 {m} 分钟内回复。"),
        Lang::Ru => {
            format!("Я передал этот разговор коллеге. Ответ ожидается примерно в течение {m} мин.")
        }
    }
}

/// The handover was queued while the job is closed: who answers after `when_local`
/// ([`crate::handover::hours::local_text`]).
pub fn closed(lang: Lang, mode: OutOfHours, when_local: &str) -> String {
    if lang == Lang::En {
        return out_of_hours_text(mode, when_local);
    }
    let w = when(lang, when_local);
    match (lang, mode) {
        (Lang::En, _) => out_of_hours_text(mode, when_local),
        (Lang::Nl, OutOfHours::Queue) => {
            format!("We zijn nu gesloten; een collega antwoordt na {w}.")
        }
        (Lang::Nl, OutOfHours::Callback) => {
            format!("We zijn nu gesloten. Een collega belt je terug na {w}.")
        }
        (Lang::Pl, OutOfHours::Queue) => {
            format!("Teraz mamy zamknięte; pracownik odpowie po {w}.")
        }
        (Lang::Pl, OutOfHours::Callback) => {
            format!("Teraz mamy zamknięte. Pracownik oddzwoni po {w}.")
        }
        (Lang::Fr, OutOfHours::Queue) => {
            format!("Nous sommes fermés pour le moment ; un collègue vous répondra après : {w}.")
        }
        (Lang::Fr, OutOfHours::Callback) => {
            format!("Nous sommes fermés pour le moment. Un collègue vous rappellera après : {w}.")
        }
        (Lang::Es, OutOfHours::Queue) => {
            format!("Ahora estamos cerrados; un compañero te responderá después del {w}.")
        }
        (Lang::Es, OutOfHours::Callback) => {
            format!("Ahora estamos cerrados. Un compañero te llamará después del {w}.")
        }
        (Lang::De, OutOfHours::Queue) => {
            format!("Wir haben gerade geschlossen; ein Kollege antwortet nach: {w}.")
        }
        (Lang::De, OutOfHours::Callback) => {
            format!("Wir haben gerade geschlossen. Ein Kollege ruft dich zurück nach: {w}.")
        }
        (Lang::Ar, OutOfHours::Queue) => {
            format!("نحن مغلقون الآن؛ سيرد عليك أحد الزملاء بعد {w}.")
        }
        (Lang::Ar, OutOfHours::Callback) => {
            format!("نحن مغلقون الآن. سيعاود أحد الزملاء الاتصال بك بعد {w}.")
        }
        (Lang::He, OutOfHours::Queue) => format!("אנחנו סגורים כעת; נציג ישיב לך אחרי {w}."),
        (Lang::He, OutOfHours::Callback) => {
            format!("אנחנו סגורים כעת. נציג יתקשר אליך בחזרה אחרי {w}.")
        }
        (Lang::Zh, OutOfHours::Queue) => format!("我们现在不在营业时间；同事会在 {w} 之后回复您。"),
        (Lang::Zh, OutOfHours::Callback) => {
            format!("我们现在不在营业时间。同事会在 {w} 之后给您回电。")
        }
        (Lang::Ru, OutOfHours::Queue) => {
            format!("Сейчас мы закрыты; коллега ответит после {w}.")
        }
        (Lang::Ru, OutOfHours::Callback) => {
            format!("Сейчас мы закрыты. Коллега перезвонит вам после {w}.")
        }
    }
}

/// `Mon 26 Oct 09:00 (Europe/Amsterdam)` without its English day and month names: `26/10 09:00 (Europe/Amsterdam)`
/// (`10月26日 …` in Chinese). Anything of another shape is kept as it is.
fn when(lang: Lang, local: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let p: Vec<&str> = local.splitn(5, ' ').collect();
    let [_, day, month, time, zone] = p[..] else {
        return local.to_owned();
    };
    let Some(m) = MONTHS.iter().position(|x| *x == month).map(|i| i + 1) else {
        return local.to_owned();
    };
    match lang {
        Lang::Zh => format!("{m}月{day}日 {time} {zone}"),
        _ => format!("{day}/{m:02} {time} {zone}"),
    }
}

/// A case the agent could not finish, handed to a colleague: that it stopped, then who answers (`follow_up`). The
/// English reply also says why (crate::runtime::reply::compose); the causes are not translated.
pub fn unfinished(lang: Lang, follow_up: &str) -> String {
    let stopped = match lang {
        Lang::En => "I couldn't finish this automatically.",
        Lang::Nl => "Ik kon dit niet automatisch afronden.",
        Lang::Pl => "Nie udało mi się dokończyć tego automatycznie.",
        Lang::Fr => "Je n'ai pas pu terminer cela automatiquement.",
        Lang::Es => "No he podido completar esto automáticamente.",
        Lang::De => "Ich konnte das nicht automatisch abschließen.",
        Lang::Ar => "لم أتمكن من إكمال هذا تلقائيًا.",
        Lang::He => "לא הצלחתי להשלים את זה באופן אוטומטי.",
        Lang::Zh => "我无法自动完成此操作。",
        Lang::Ru => "Мне не удалось завершить это автоматически.",
    };
    format!("{stopped} {follow_up}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_map_to_the_widgets_languages() {
        for (tag, want) in [
            ("nl", Lang::Nl),
            ("nl-BE", Lang::Nl),
            ("ZH_Hant", Lang::Zh),
            ("iw", Lang::He),
            ("pt-BR", Lang::En),
            ("", Lang::En),
        ] {
            assert_eq!(Lang::of(Some(tag)), want, "{tag}");
        }
        assert_eq!(Lang::of(None), Lang::En);
    }

    /// @verify=CHAT-BLOCK-1: the default block text promises no follow-up
    /// CHAT-BLOCK-1: a block creates no handover, so no language promises a follow-up, an email or a time.
    #[test]
    fn a_block_promises_nothing_in_any_language() {
        let mut seen = std::collections::BTreeSet::new();
        for l in LANGS {
            let t = blocked(l);
            assert!(seen.insert(t), "{l:?} has its own text");
            let low = t.to_lowercase();
            for word in [
                "mail",
                "correo",
                "courriel",
                "почт",
                "邮",
                "بريد",
                "אימייל",
                "follow up",
                "shortly",
                "today",
            ] {
                assert!(!low.contains(word), "{l:?} promises {word}: {t}");
            }
            assert!(!t.chars().any(|c| c.is_ascii_digit()), "{l:?}: {t}");
        }
    }

    /// @verify=CHAT-ETA-1: no opening hours are set
    /// CHAT-ETA-1: without a worked-out time no language names one; with one, every language does.
    #[test]
    fn a_handover_names_a_time_only_when_given_one() {
        for l in LANGS {
            assert!(!handed_over(l).chars().any(|c| c.is_ascii_digit()), "{l:?}");
            assert!(handed_over_within(l, 45).contains("45"), "{l:?}");
        }
    }

    /// @verify=CHAT-ETA-2: a handover outside opening hours
    /// CHAT-ETA-2: every language says when a colleague answers, without English day or month names.
    #[test]
    fn closed_names_the_next_opening_in_every_language() {
        let local = "Mon 26 Oct 09:00 (Europe/Amsterdam)";
        assert_eq!(
            closed(Lang::En, OutOfHours::Queue, local),
            "We're closed right now; a colleague will reply after Mon 26 Oct 09:00 (Europe/Amsterdam)."
        );
        for l in LANGS {
            for mode in [OutOfHours::Queue, OutOfHours::Callback] {
                let t = closed(l, mode, local);
                assert!(t.contains("09:00 (Europe/Amsterdam)"), "{l:?}: {t}");
                if l != Lang::En {
                    assert!(!t.contains("Mon") && !t.contains("Oct"), "{l:?}: {t}");
                }
            }
        }
        assert!(closed(Lang::Nl, OutOfHours::Queue, local).contains("na 26/10 09:00"));
        assert!(closed(Lang::Zh, OutOfHours::Queue, local).contains("10月26日 09:00"));
    }
}
