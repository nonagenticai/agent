//! Site-deictic query expansion for the knowledge retrieval (issue #294): a visitor question that refers to the
//! site itself ("this site", "your website", "you", "your company") names nothing a reranker can match.
//!
//! Measured 2026-12-28 against the live site stores (bge-reranker-v2-m3 on the deployment's rerank provider):
//! "What does this site offer?" scores 0.00-0.16 against every passage of the site's own knowledge — below
//! [`MIN_HIT_SCORE`] 0.35 — so the FAQ turn was ungrounded (`answer_grounding.dont_know`) and handed over on
//! nonagentic.ai, raisemytickets.com and merqi.nl, while the same question naming the site ("What does Non-Agentic
//! offer?", "What does RaiseMyTickets offer?", "What does Merqi offer?") scores 0.65-0.99. The visitor's words are
//! fine; the query is missing the site it is about.
//!
//! The job's own public name is in its folded `identity` instruction ("You are the assistant on nonagentic.ai, the
//! personal site of George Dekker — ..." / "You are the assistant on merqi.nl, the public website of Merqi — ..."):
//! the host after "the assistant on" and the brand after "site of". When the asked question finds no permitted hit
//! at or above the floor — or only a weak one below [`CONFIDENT_HIT_SCORE`] — [`search_for_question`] retries the
//! one kind search with the deictic phrase replaced by that name (`<Brand> (<host>)` when a brand is named, else
//! the host) and keeps the retry only when it is grounded and scores higher.
//! A question that already grounds confidently is never rewritten, and a question with no site reference is never
//! expanded.
//!
//! Measured live 2026-12-29 (deployed 6704011f): "What do you offer?" on nonagentic.ai found a 0.427 hit against
//! the asked text — above [`MIN_HIT_SCORE`] 0.35, so the retry never ran — and the answer model left it uncited on
//! 1 of 3 runs (`answer_grounding` `dont_know`, `success_criteria_unmet`, handover); the expanded text "What do
//! George Dekker (nonagentic.ai) offer?" scored 0.756 and grounded on every run. The expanded queries measured
//! 0.73–0.94 on the three public sites.
//!
//! Multi-language (issue #307): the phrase, pronoun and question-form lists cover the languages the public sites
//! publish (English, Dutch, German, French, Spanish, Polish, Russian, Arabic, Hebrew, Chinese). Measured on the
//! live merqi.nl store (8 language sources): "Wat biedt deze site aan?" 0.005 -> "Wat biedt Merqi (merqi.nl)
//! aan?" 0.759; "Was bietet diese Seite an?" 0.002 -> 0.743; "Que propose ce site ?" 0.006 -> 0.774; "¿Qué ofrece
//! este sitio?" 0.006 -> 0.780; "Co oferuje ta strona?" 0.003 -> 0.582; "Что предлагает этот сайт?" 0.004 ->
//! 0.691; "ماذا يقدم هذا الموقع؟" 0.003 -> 0.695; "מה מציע האתר הזה?" 0.004 -> 0.789; "这个网站提供什么？" 0.006 ->
//! 0.926. Case folding is Unicode-safe without changing byte offsets (`fold`), and Chinese phrases match without a
//! space boundary (`separates`).

use crate::design::JobRef;
use crate::knowledge::ground::{self, MIN_HIT_SCORE};
use crate::knowledge::kinds;
use crate::knowledge::stores::LeafSetAnswer;
use crate::runtime::design::RuntimeDesign;
use crate::state::AppState;
use crate::strata::rag::QueryReq;
use uuid::Uuid;

/// A hit at or above this score is a confident match: a site-deictic question that already finds one is not
/// rewritten. Between [`MIN_HIT_SCORE`] (0.35, the floor) and this score the asked text found only a weak passage:
/// the answer model may leave it uncited (measured 0.427 on nonagentic.ai, uncited on 1 of 3 runs, handover) while
/// the site-name expansion scores 0.73–0.94 and grounds every time. 0.6 sits between the weak 0.427 and the lowest
/// confident expansion measured (0.728).
pub const CONFIDENT_HIT_SCORE: f32 = 0.6;

/// The job's public site name, read from its folded `identity` instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteName {
    /// The host the assistant is on ("nonagentic.ai", "raisemytickets.com", "merqi.nl").
    pub host: String,
    /// The brand the identity names after "site of" / "website of" ("Merqi", "RaiseMyTickets", "George Dekker"),
    /// when one is named.
    pub brand: Option<String>,
}

impl SiteName {
    /// The name substituted into an expanded query: `<Brand> (<host>)` when a brand is named, else the host.
    pub fn phrase(&self) -> String {
        match &self.brand {
            Some(b) => format!("{b} ({})", self.host),
            None => self.host.clone(),
        }
    }

    /// The brand alone, else the host.
    pub fn short(&self) -> &str {
        self.brand.as_deref().unwrap_or(&self.host)
    }
}

/// The phrases that name the site itself, in the languages the public sites publish (English, Dutch, German,
/// French, Spanish, Polish, Russian, Arabic, Hebrew, Chinese). Longer phrases are tried first, so "this website"
/// is replaced whole before "this site" could match inside it. A site phrase is replaced whole by the site name.
pub const SITE_PHRASES: &[&str] = &[
    // English
    "this website",
    "this web site",
    "this site",
    "this company",
    "this business",
    "this service",
    "this platform",
    "this page",
    "your website",
    "your web site",
    "your site",
    "your company",
    "your business",
    "your service",
    "your platform",
    // Dutch
    "deze website",
    "deze web site",
    "deze webpagina",
    "deze site",
    "deze pagina",
    "dit bedrijf",
    "deze firma",
    "deze organisatie",
    "deze onderneming",
    "deze dienst",
    "deze dienstverlening",
    "dit platform",
    "deze applicatie",
    "deze oplossing",
    "jullie website",
    "jullie site",
    "jullie bedrijf",
    "jullie platform",
    "jullie diensten",
    "jouw website",
    "jouw site",
    "jouw bedrijf",
    "uw website",
    "uw site",
    "uw bedrijf",
    // German
    "diese webseite",
    "diese web-seite",
    "diese website",
    "diese seite",
    "diese firma",
    "dieses unternehmen",
    "diese organisation",
    "diese plattform",
    "diese dienstleistung",
    "diese dienst",
    "diesen service",
    "dieses angebot",
    "eure webseite",
    "eure website",
    "eure seite",
    "euer unternehmen",
    "eure firma",
    "ihre webseite",
    "ihre website",
    "ihre seite",
    "ihr unternehmen",
    "ihre firma",
    "ihre plattform",
    // French
    "ce site web",
    "ce site",
    "cette page",
    "cette entreprise",
    "cette société",
    "cette plateforme",
    "cette plate-forme",
    "cette solution",
    "cette application",
    "votre site web",
    "votre site",
    "votre entreprise",
    "votre société",
    "votre plateforme",
    "vos services",
    // Spanish
    "este sitio web",
    "este sitio",
    "esta página",
    "esta web",
    "esta empresa",
    "esta compañía",
    "esta plataforma",
    "esta solución",
    "su sitio web",
    "su sitio",
    "su empresa",
    "vuestro sitio web",
    "vuestro sitio",
    "vuestra empresa",
    "vuestra plataforma",
    "sus servicios",
    "tus servicios",
    // Polish
    "ta witryna internetowa",
    "ta witryna",
    "ta strona",
    "tę stronę",
    "tej strony",
    "ta firma",
    "to przedsiębiorstwo",
    "ta platforma",
    "wasza witryna",
    "wasza strona",
    "wasza firma",
    "wasza platforma",
    "twoja firma",
    "twoja strona",
    "wasze usługi",
    // Russian
    "этот веб-сайт",
    "этот сайт",
    "эта страница",
    "данный сайт",
    "эта компания",
    "ваша компания",
    "ваш сайт",
    "ваша платформа",
    "эта платформа",
    "ваши услуги",
    "этот сервис",
    "эта фирма",
    // Arabic
    "هذا الموقع",
    "هذه الصفحة",
    "هذه الشركة",
    "هذا المتجر",
    "هذه المنصة",
    "موقعكم",
    "شركتكم",
    "منصتكم",
    // Hebrew
    "האתר הזה",
    "העמוד הזה",
    "החברה הזאת",
    "הפלטפורמה הזאת",
    "האתר שלכם",
    "החברה שלכם",
    // Chinese
    "这个网站",
    "这个站点",
    "这个页面",
    "这个平台",
    "这个公司",
    "你们公司",
    "贵公司",
];

/// The question openers that make a pronoun ("you"/"your", "jullie", "ihr", "vous", ...) refer to the site (and not
/// to a task: "Can you reset my password?" is a request and is left alone).
pub const QUESTION_TRIGGERS: &[&str] = &[
    // English
    "what do you",
    "what can you",
    "what are you",
    "who are you",
    "what services do you",
    "what does this",
    "what is this",
    "tell me about you",
    "tell me about this",
    "about you",
    "about your",
    // Dutch
    "wat doet",
    "wat doen",
    "wat biedt",
    "wat bieden",
    "wat kan",
    "wat kun",
    "wat kunnen",
    "wat is dit",
    "wat is deze",
    "wie zijn jullie",
    "wie is dit",
    "wat voor bedrijf",
    "vertel over jullie",
    "vertel over deze",
    "wat is jullie",
    "wie is deze",
    // German
    "was macht",
    "was machen",
    "was bietet",
    "was bieten",
    "was kann",
    "was können",
    "was ist das",
    "was ist diese",
    "was ist dieses",
    "wer seid",
    "wer ist das",
    "erzähl über euch",
    "erzähl über diese",
    "was ist euer",
    "was ist ihr",
    "was ist ihre",
    "was für ein unternehmen",
    // French
    "que fait",
    "que faites",
    "que propose",
    "que proposez",
    "que pouvez",
    "que peut",
    "qu'est-ce que vous",
    "que vous faites",
    "qui êtes",
    "qui est ce",
    "parlez-moi de vous",
    "parlez-moi de ce",
    "à quoi sert",
    "que vendez",
    "que vend",
    // Spanish
    "qué hace",
    "qué hacen",
    "qué ofrece",
    "qué ofrecen",
    "quiénes son",
    "quién es",
    "qué es este",
    "qué es esta",
    "qué pueden",
    "qué puede",
    "a qué se dedican",
    "a qué se dedica",
    "háblame de ustedes",
    "háblame de esta",
    "háblame de este",
    "qué venden",
    "qué vendéis",
    // Polish
    "co robi",
    "co robicie",
    "co oferuje",
    "co oferujecie",
    "czym się zajmuje",
    "czym się zajmujecie",
    "kim jesteście",
    "kim jest",
    "co możecie",
    "co można",
    "opowiedz o was",
    "opowiedz o tej",
    "co to za firma",
    // Russian
    "что предлагает",
    "что делает",
    "что делаете",
    "кто вы",
    "чем вы занимаетесь",
    "что вы",
    "что умеет",
    "расскажите о вас",
    "расскажите об этом",
    "что это за",
    // Arabic
    "ماذا يقدم",
    "ماذا تقدم",
    "ماذا تفعل",
    "ما هو هذا",
    "من أنتم",
    "ما الذي تقدم",
    // Hebrew
    "מה מציע",
    "מה עושה",
    "מי אתם",
    "מה אתם",
    "מה מציעה",
    "מה עושים",
    "במה אתם",
    // Chinese
    "这个网站",
    "你们是",
    "你们做",
    "你们提供",
    "你们是谁",
];

/// One language's generic price questions: the wording that finds the site's own pricing answer (`{brand}` is
/// [`SiteName::short`], `{tail}` the general qualifier asked with it), the question forms, and the qualifiers.
struct PriceForms {
    rewrite: &'static str,
    forms: &'static [&'static str],
    /// What may follow a form ("per user", "for a small team"); `#` is any number.
    tails: &'static [&'static str],
}

/// A form matches when it is the whole question, alone or with one of its tails ([`price_question`]), whatever greeting
/// or filler surrounds it. English questions with anything else around the form are handled by [`PRICE_FORMS`]. A form
/// that points at an earlier topic ("how much is it?", "wat kost dit?") is left out: the search does not know the
/// conversation. Measured on two public sites (issue #313, 2026-12-30): the bare rewrites score 0.58 or higher, the
/// rewrites with a tail 0.40 or higher, and the asked texts 0.15 or lower ("how does pricing work" up to 0.80). Polish
/// and Russian have no tails: their rewrites with one stay below the floor on one of the two sites.
const PRICE_QUESTIONS: &[PriceForms] = &[
    PriceForms {
        rewrite: "how does the pricing of {brand} work{tail}?",
        forms: &[
            "how much does it cost",
            "what does it cost",
            "what is the price",
            "what are the prices",
            "what is the cost",
            "how does pricing work",
            "how does the pricing work",
        ],
        tails: &[
            "for a team",
            "for a small team",
            "for my team",
            "for a company",
            "for our company",
            "for a business",
            "for # people",
            "for # users",
            "per user",
            "per person",
            "per seat",
            "per month",
            "per year",
            "per user per month",
            "a month",
        ],
    },
    PriceForms {
        rewrite: "Hoe werkt de prijsstelling van {brand}{tail}?",
        forms: &[
            "wat kost het",
            "hoeveel kost het",
            "wat is de prijs",
            "wat zijn de prijzen",
            "wat zijn de kosten",
        ],
        tails: &["voor een klein team", "per gebruiker"],
    },
    PriceForms {
        rewrite: "Wie funktioniert die Preisgestaltung von {brand}{tail}?",
        forms: &[
            "was kostet das",
            "was kostet es",
            "wie viel kostet das",
            "wie viel kostet es",
            "wieviel kostet das",
            "was ist der preis",
            "was sind die preise",
            "wie hoch sind die kosten",
        ],
        tails: &["für ein kleines team", "pro benutzer", "pro monat"],
    },
    PriceForms {
        rewrite: "Comment fonctionne la tarification de {brand}{tail} ?",
        forms: &[
            "combien ça coûte",
            "combien ca coute",
            "combien cela coûte",
            "combien est-ce que ça coûte",
            "ça coûte combien",
            "quel est le prix",
            "quels sont les prix",
            "quels sont les tarifs",
        ],
        tails: &["pour une petite équipe", "par utilisateur"],
    },
    PriceForms {
        rewrite: "¿Cómo funcionan los precios de {brand}{tail}?",
        forms: &[
            "cuánto cuesta",
            "cuanto cuesta",
            "cuál es el precio",
            "cuáles son los precios",
        ],
        tails: &["para un equipo pequeño", "por usuario", "al mes"],
    },
    PriceForms {
        rewrite: "Jak działa cennik {brand}{tail}?",
        forms: &[
            "ile to kosztuje",
            "ile kosztuje",
            "jaka jest cena",
            "jakie są ceny",
        ],
        tails: &[],
    },
    PriceForms {
        rewrite: "Какие цены у {brand}{tail}?",
        forms: &[
            "сколько это стоит",
            "сколько стоит",
            "какая цена",
            "какие цены",
        ],
        tails: &[],
    },
    PriceForms {
        rewrite: "كيف يعمل تسعير {brand}{tail}؟",
        forms: &["كم يكلف", "كم السعر", "ما هو السعر", "ما هي الأسعار"],
        tails: &["لفريق صغير", "لكل مستخدم", "شهريا", "شهرياً", "شهريًا"],
    },
    PriceForms {
        rewrite: "איך עובד התמחור של {brand}{tail}?",
        forms: &["כמה זה עולה", "מה המחיר", "מה המחירים"],
        tails: &["לצוות קטן", "למשתמש", "לחודש"],
    },
    PriceForms {
        rewrite: "{brand} 的定价是怎样的{tail}？",
        forms: &["多少钱", "要多少钱", "价格是多少"],
        tails: &[],
    },
];

/// Whole questions about reaching the site that name nobody (`{site}` / `{brand}` as above). Measured 2026-12-30:
/// "How can I get in touch?" scores 0.12 or lower on three public sites, naming the site 0.97 and 0.98 on the two
/// that publish contact details; "How do I request early access?" 0.245 on the site that offers it, 0.832 naming it.
const SITE_REQUESTS: &[(&str, &str)] = &[
    ("how can i get in touch", "how can i contact {site}?"),
    ("how do i get in touch", "how do i contact {site}?"),
    (
        "how can i request early access",
        "how can i request early access to {brand}?",
    ),
    (
        "how do i request early access",
        "how do i request early access to {brand}?",
    ),
];

/// The English price forms replaced inside a longer question ("Hi all, how much does it cost for a large team?"),
/// unless it names a purchase ([`PURCHASES`]).
const PRICE_FORMS: &[(&str, &str)] = &[
    (
        "how much does it cost",
        "how does the pricing of {brand} work",
    ),
    ("what does it cost", "how does the pricing of {brand} work"),
    (
        "what is the price?",
        "how does the pricing of {brand} work?",
    ),
    (
        "what are the prices?",
        "how does the pricing of {brand} work?",
    ),
    ("what is the cost?", "how does the pricing of {brand} work?"),
];

/// What a visitor owns or ordered: "How much does it cost to ship my parcel?" asks about the parcel, not about what the
/// site sells, so an English question with one of these words keeps its price form.
const PURCHASES: &[&str] = &[
    "ticket",
    "tickets",
    "order",
    "orders",
    "parcel",
    "parcels",
    "shipment",
    "shipments",
    "ship",
    "shipping",
    "delivery",
    "deliveries",
    "invoice",
    "invoices",
    "item",
    "items",
    "return",
    "returns",
    "refund",
    "refunds",
    "booking",
    "bookings",
    "reservation",
    "reservations",
    "repair",
    "repairs",
];

/// Greetings and filler around a whole question ("Hi there, how much does it cost, please?"); a phrase comes before
/// the shorter one it starts with.
const FILLERS: &[&str] = &[
    // English
    "hello there",
    "hello",
    "hi there",
    "hi",
    "hey there",
    "hey",
    "good morning",
    "good afternoon",
    "good evening",
    "please",
    "thank you",
    "thanks",
    "okay",
    "ok",
    "so",
    "and",
    // Dutch
    "hallo",
    "hoi",
    "goedendag",
    "goedemorgen",
    "goedemiddag",
    "goedenavond",
    "alstublieft",
    "alsjeblieft",
    "bedankt",
    "dus",
    // German
    "guten tag",
    "guten morgen",
    "guten abend",
    "bitte",
    "danke",
    "und",
    "also",
    // French
    "bonjour",
    "bonsoir",
    "s'il vous plaît",
    "s'il te plaît",
    "merci",
    "et",
    // Spanish
    "hola",
    "buenos días",
    "buenas tardes",
    "por favor",
    "gracias",
    "y",
    // Polish
    "dzień dobry",
    "cześć",
    "proszę",
    "dziękuję",
    // Russian
    "здравствуйте",
    "добрый день",
    "привет",
    "пожалуйста",
    "спасибо",
    // Arabic
    "مرحبا",
    "من فضلك",
    "شكرا",
    // Hebrew
    "שלום",
    "בבקשה",
    "תודה",
    // Chinese
    "你好",
    "您好",
    "请问",
    "谢谢",
];

/// Question forms whose subject is the site ("who are you?", "Wer seid ihr?", "¿Qué hacen?", "Czym się
/// zajmujecie?") where replacing only a pronoun would not read as a question about the site: the whole form is
/// replaced by a third-person form naming the site (`{site}` is [`SiteName::phrase`]).
pub const QUESTION_FORMS: &[(&str, &str)] = &[
    // Dutch
    ("wie zijn jullie", "wie is {site}"),
    ("wat doen jullie", "wat doet {site}"),
    ("wat is dit voor bedrijf", "wat is {site}"),
    ("wat doet dit bedrijf", "wat doet {site}"),
    ("wat is dit", "wat is {site}"),
    ("wat is deze site", "wat is {site}"),
    // German
    ("wer seid ihr", "wer ist {site}"),
    ("was ist das für ein unternehmen", "was ist {site}"),
    ("was ist das", "was ist {site}"),
    ("was macht ihr", "was macht {site}"),
    ("was könnt ihr", "was kann {site}"),
    ("was bietet ihr an", "was bietet {site} an"),
    ("was macht diese firma", "was macht {site}"),
    ("was kann diese seite", "was kann {site}"),
    // French
    ("qui êtes-vous", "qui est {site}"),
    ("que faites-vous", "que fait {site}"),
    ("que proposez-vous", "que propose {site}"),
    ("que pouvez-vous faire", "que peut faire {site}"),
    ("qu'est-ce que vous faites", "que fait {site}"),
    ("que vend votre entreprise", "que vend {site}"),
    // Spanish
    ("quiénes son ustedes", "quién es {site}"),
    ("quiénes sois", "quién es {site}"),
    ("quiénes son", "quién es {site}"),
    ("qué hacen ustedes", "qué hace {site}"),
    ("qué hacen", "qué hace {site}"),
    ("qué ofrecen ustedes", "qué ofrece {site}"),
    ("qué ofrecen", "qué ofrece {site}"),
    ("qué ofrecéis", "qué ofrece {site}"),
    ("qué pueden hacer", "qué puede hacer {site}"),
    ("a qué se dedican", "a qué se dedica {site}"),
    ("a qué os dedicáis", "a qué se dedica {site}"),
    ("qué es este sitio", "qué es {site}"),
    ("qué es esta página", "qué es {site}"),
    // Polish
    ("kim jesteście", "kim jest {site}"),
    ("czym się zajmujecie", "czym się zajmuje {site}"),
    ("co robicie", "co robi {site}"),
    ("co oferujecie", "co oferuje {site}"),
    ("co możecie zrobić", "co może {site} zrobić"),
    ("co to za firma", "co to za firma {site}"),
    // Russian
    ("кто вы", "кто {site}"),
    ("чем вы занимаетесь", "чем занимается {site}"),
    ("что вы делаете", "что делает {site}"),
    ("что вы предлагаете", "что предлагает {site}"),
    ("что вы умеете", "что умеет {site}"),
    ("что предлагает этот сайт", "что предлагает {site}"),
    ("что это за компания", "что такое {site}"),
    ("что это за сайт", "что такое {site}"),
    // Arabic
    ("ماذا تفعلون", "ماذا تفعل {site}"),
    ("ماذا تقدمون", "ماذا تقدم {site}"),
    ("ما الذي تقدمونه", "ما الذي يقدمه {site}"),
    ("من أنتم", "من هو {site}"),
    // Hebrew
    ("מי אתם", "מי הוא {site}"),
    ("מה אתם עושים", "מה עושה {site}"),
    ("במה אתם עוסקים", "במה עוסק {site}"),
    ("מה מציע האתר הזה", "מה מציע {site}"),
    // Chinese
    ("你们是做什么的", "{site} 是做什么的"),
    ("你们公司是做什么的", "{site} 是做什么的"),
    ("这个网站是做什么的", "{site} 是做什么的"),
    ("这个平台是做什么的", "{site} 是做什么的"),
    ("这个网站提供什么", "{site} 提供什么"),
    ("你们提供什么", "{site} 提供什么"),
    ("你们做什么", "{site} 做什么"),
    ("你们是谁", "{site} 是谁"),
    // English generic forms that ask about the site/product as "it" or "them"
    ("what does it do", "what does {site} do"),
    ("what can it do", "what can {site} do"),
    ("what does it offer", "what does {site} offer"),
    ("what does it include", "what does {site} include"),
    ("what is it for", "what is {site} for"),
    ("what is it", "what is {site}"),
    ("who is it for", "who is {site} for"),
    ("is it right for my team", "is {site} right for my team"),
    ("is it right for me", "is {site} right for me"),
    ("is it right for us", "is {site} right for us"),
    ("how does it work", "how does {site} work"),
    ("how do i contact them", "how do i contact {site}"),
    ("how can i contact them", "how can i contact {site}"),
    ("how do i reach them", "how do i reach {site}"),
    ("how can i reach them", "how can i reach {site}"),
    (
        "what is the platform architecture",
        "what is the {site} architecture",
    ),
    (
        "what are the features of the platform",
        "what are the features of {site}",
    ),
    (
        "what channels does the platform support",
        "what channels does {site} support",
    ),
    ("what does the platform do", "what does {site} do"),
    ("what can the platform do", "what can {site} do"),
    ("how does the platform work", "how does {site} work"),
    ("what is the platform", "what is {site}"),
    ("tell me about the platform", "tell me about {site}"),
    (
        "how does knowledge search work",
        "how does {site} knowledge search work",
    ),
    ("what is the api?", "what is the {site} api?"),
    (
        "what ticketing systems do you",
        "what ticketing systems do {site}",
    ),
    ("what integrations do you", "what integrations do {site}"),
    ("what channels do you", "what channels do {site}"),
    ("what languages do you", "what languages do {site}"),
    ("what systems do you", "what systems do {site}"),
    ("how do i contact you", "how do i contact {site}"),
    ("how can i contact you", "how can i contact {site}"),
];

/// The pronouns that address the site (and not a task), replaced by the site name once a trigger matched. Longer
/// pronouns first so "yours" is replaced before "your" and "вашего" before "ваш".
pub const PRONOUNS: &[&str] = &[
    // English
    "yourself",
    "you're",
    "yours",
    "your",
    "you",
    // Dutch
    "jullie",
    "jouw",
    "uw",
    "je",
    // German
    "euch",
    "euer",
    "eure",
    "eurem",
    "euren",
    "ihnen",
    "ihre",
    "ihren",
    "ihrem",
    "ihr",
    // French
    "vous",
    "votre",
    "vos",
    // Spanish
    "ustedes",
    "vuestro",
    "vuestra",
    "vuestros",
    "vuestras",
    // Polish
    "wasza",
    "wasze",
    "waszej",
    "waszą",
    "waszych",
    "waszym",
    // Russian
    "вашего",
    "вашей",
    "вашу",
    "ваша",
    "ваше",
    "ваши",
    "ваш",
    "вас",
    "вам",
    "вы",
    // Arabic
    "أنتم",
    "لكم",
    // Hebrew
    "אתם",
    "אתכם",
    "שלכם",
    // Chinese
    "你们",
];

/// The site name of a folded `identity` instruction text; `None` when it does not name the site.
pub fn site_name_of(identity: &str) -> Option<SiteName> {
    let lower = identity.to_ascii_lowercase();
    let start = lower.find("the assistant on ")? + "the assistant on ".len();
    let rest = &identity[start..];
    let host = rest
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?
        .trim()
        .trim_end_matches('.')
        .to_string();
    // a host names a dot (a bare word is not a site name)
    if host.is_empty() || !host.contains('.') || host.len() > 80 {
        return None;
    }
    let brand = ["website of ", "web site of ", "site of "]
        .iter()
        .find_map(|needle| {
            let idx = lower.find(needle)?;
            let tail = &identity[idx + needle.len()..];
            let end = tail
                .find(['—', '–', '.', ',', ';', '\n', '(', ')'])
                .unwrap_or(tail.len());
            let b = tail[..end].trim().trim_end_matches(['-', ' ']).trim();
            (!b.is_empty() && b.len() <= 60 && b.split_whitespace().count() <= 4)
                .then(|| b.to_string())
        });
    Some(SiteName { host, brand })
}

/// The job's site name from its folded `identity` instruction.
pub fn site_name(design: &RuntimeDesign) -> Option<SiteName> {
    design
        .instructions
        .iter()
        .find(|i| i.key == "identity")
        .and_then(|i| site_name_of(&i.text))
}

/// Lowercase for matching without changing the byte length, so an offset found in the folded copy addresses the
/// same bytes of the original. A char whose full lowercase is one char of the same UTF-8 length is folded; anything
/// else (e.g. `İ` → `i̇`) is kept. ASCII-only folding would leave `Что`/`Что` uppercase and never match `что`.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut it = c.to_lowercase();
            match (it.next(), it.next()) {
                (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
                _ => c,
            }
        })
        .collect()
}

/// A char that separates words in the scripts here: anything that is not a letter/digit, or a CJK ideograph
/// (Chinese is written without spaces, so the ideographs beside a phrase are not a Latin word boundary).
fn separates(c: char) -> bool {
    !c.is_alphanumeric()
        || matches!(
            c as u32,
            0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x2fa1f
        )
}

/// `hay` with every word-boundary occurrence of `needle` (case-insensitive, Unicode-safe) replaced by `with`.
fn replace_word_ci(hay: &str, needle: &str, with: &str) -> String {
    let n_lower = fold(needle);
    if n_lower.is_empty() {
        return hay.to_string();
    }
    let lower = fold(hay);
    let n = n_lower.len();
    let mut out = String::with_capacity(hay.len());
    let mut at = 0usize;
    while let Some(pos) = lower[at..].find(&n_lower) {
        let start = at + pos;
        let end = start + n;
        let before_ok = hay[..start].chars().next_back().is_none_or(separates);
        let after_ok = hay[end..].chars().next().is_none_or(separates);
        out.push_str(&hay[at..start]);
        if before_ok && after_ok {
            out.push_str(with);
        } else {
            out.push_str(&hay[start..end]);
        }
        at = end;
    }
    out.push_str(&hay[at..]);
    out
}

/// Longest needles first, so a phrase or pronoun is replaced whole before a shorter one could match inside it.
fn longest_first(mut items: Vec<&str>) -> Vec<&str> {
    items.sort_by_key(|p| std::cmp::Reverse(p.len()));
    items
}

/// `text` as a whole question, for an exact comparison: lowercase, single spaces, without the punctuation, greetings
/// and filler around it.
fn whole_question(text: &str) -> String {
    let edges = |c: char| !c.is_alphanumeric();
    let folded = fold(text).replace('’', "'");
    let words = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut asked = words.trim_matches(edges);
    while let Some(rest) = FILLERS.iter().find_map(|f| {
        asked
            .strip_prefix(f)
            .filter(|rest| rest.starts_with(separates))
            .or_else(|| {
                asked
                    .strip_suffix(f)
                    .filter(|rest| rest.ends_with(separates))
            })
    }) {
        asked = rest.trim_matches(edges);
    }
    asked.to_owned()
}

/// Does `text` name something the visitor owns or ordered ([`PURCHASES`])?
fn names_a_purchase(text: &str) -> bool {
    fold(text)
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| PURCHASES.contains(&w))
}

/// Is `tail` the qualifier `pattern`, where `#` stands for any number?
fn is_tail(tail: &str, pattern: &str) -> bool {
    let number = |w: &str| {
        w.starts_with(|c: char| c.is_ascii_digit())
            && w.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '-'))
    };
    let (mut asked, mut wanted) = (tail.split(' '), pattern.split(' '));
    loop {
        match (asked.next(), wanted.next()) {
            (None, None) => return true,
            (Some(a), Some(w)) if a == w || (w == "#" && number(a)) => {}
            _ => return false,
        }
    }
}

/// The rewrite of a whole price question ([`PRICE_QUESTIONS`]), or `None` when `text` asks anything more than that.
fn price_question(text: &str, site: &SiteName) -> Option<String> {
    let asked = whole_question(text);
    PRICE_QUESTIONS.iter().find_map(|p| {
        let tail = p.forms.iter().find_map(|form| {
            let rest = asked.strip_prefix(form)?;
            let known = |tail: &str| p.tails.iter().any(|t| is_tail(tail, t));
            (rest.is_empty() || rest.strip_prefix(' ').is_some_and(known)).then_some(rest)
        })?;
        Some(
            p.rewrite
                .replace("{brand}", site.short())
                .replace("{tail}", tail),
        )
    })
}

/// The rewrite of a whole question about reaching the site ([`SITE_REQUESTS`]).
fn site_request(text: &str, site: &SiteName) -> Option<String> {
    let asked = whole_question(text);
    SITE_REQUESTS
        .iter()
        .find(|(form, _)| *form == asked)
        .map(|(_, with)| {
            with.replace("{site}", &site.phrase())
                .replace("{brand}", site.short())
        })
}

/// The expanded query for a site-deictic question, or `None` when `text` does not refer to the site itself.
/// A question form ("wer seid ihr", ...) is replaced by a third-person form naming the site; a site phrase
/// ("this site", "deze site", "cette page", ...) is replaced whole; the pronouns ("you", "jullie", "ihr",
/// "vous", ...) are replaced on word boundaries. A whole price question ([`price_question`]) and
/// a question about reaching the site ([`site_request`]) are replaced whole; an English price form inside a longer
/// question is replaced in place ([`PRICE_FORMS`]). The caller retries the search with it only when the asked text
/// found nothing grounded.
pub fn expansion(text: &str, site: &SiteName) -> Option<String> {
    if let Some(q) = price_question(text, site).or_else(|| site_request(text, site)) {
        return Some(q);
    }
    let lower = fold(text);
    let has = |p: &str| {
        let f = fold(p);
        !f.is_empty() && lower.contains(f.as_str())
    };
    let mut forms: Vec<&(&str, &str)> = QUESTION_FORMS.iter().collect();
    if !names_a_purchase(text) {
        forms.extend(PRICE_FORMS);
    }
    let triggered = SITE_PHRASES.iter().any(|p| has(p))
        || QUESTION_TRIGGERS.iter().any(|p| has(p))
        || forms.iter().any(|(p, _)| has(p));
    if !triggered {
        return None;
    }
    let name = site.phrase();
    let mut out = text.to_string();
    forms.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    for form in forms {
        let with = form
            .1
            .replace("{site}", &name)
            .replace("{brand}", site.short());
        out = replace_word_ci(&out, form.0, &with);
    }
    for p in longest_first(SITE_PHRASES.to_vec()) {
        out = replace_word_ci(&out, p, &name);
    }
    for p in longest_first(PRONOUNS.to_vec()) {
        out = replace_word_ci(&out, p, &name);
    }
    let out = out.trim().to_string();
    (out != text.trim() && !out.is_empty()).then_some(out)
}

/// The best score among the permitted hits at or above [`MIN_HIT_SCORE`] (`None` when nothing is grounded) — the
/// same rule the triage and the answer step apply ([`ground::permitted`], [`ground::score_of`], the floor).
pub fn best_grounded_score(answer: &LeafSetAnswer) -> Option<f32> {
    answer
        .resp
        .results
        .iter()
        .filter(|h| ground::permitted(h, &answer.searched))
        .map(ground::score_of)
        .filter(|s| *s >= MIN_HIT_SCORE)
        .fold(None, |acc: Option<f32>, s| {
            Some(acc.map_or(s, |a| a.max(s)))
        })
}

/// One kind search for a visitor question: the asked text; when it has no permitted hit at or above
/// [`MIN_HIT_SCORE`] — or only a weak one below [`CONFIDENT_HIT_SCORE`] — and the question refers to the site
/// itself, one retry with the site's public name substituted ([`expansion`]), kept only when it is grounded and
/// scores higher. Returns the answer and the query that produced it. A failed retry is logged and never fails the
/// turn: the first answer stands.
#[allow(clippy::too_many_arguments)]
pub async fn search_for_question(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    design: &RuntimeDesign,
    stage: &str,
    kind: &str,
    text: &str,
    top_k: Option<usize>,
) -> crate::error::ApiResult<(LeafSetAnswer, String)> {
    let asked = QueryReq {
        query: text.to_owned(),
        top_k,
        ..QueryReq::default()
    };
    let first = kinds::search(st, tenant, job, stage, kind, &design.of, &asked).await?;
    if best_grounded_score(&first).is_some_and(|s| s >= CONFIDENT_HIT_SCORE) {
        return Ok((first, text.to_owned()));
    }
    let Some(expanded) = site_name(design).and_then(|site| expansion(text, &site)) else {
        return Ok((first, text.to_owned()));
    };
    let retry = QueryReq {
        query: expanded.clone(),
        top_k,
        ..QueryReq::default()
    };
    let second = match kinds::search(st, tenant, job, stage, kind, &design.of, &retry).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(
                tenant = %tenant,
                job = %job.key,
                stage,
                kind,
                code = e.code(),
                "knowledge_query_expansion_failed"
            );
            return Ok((first, text.to_owned()));
        }
    };
    let better = match (best_grounded_score(&first), best_grounded_score(&second)) {
        (None, Some(_)) => true,
        (Some(a), Some(b)) => b > a,
        _ => false,
    };
    if better {
        tracing::info!(
            tenant = %tenant,
            job = %job.key,
            stage,
            kind,
            "knowledge_query_expanded"
        );
        Ok((second, expanded))
    } else {
        Ok((first, text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_site_name_is_read_from_the_identity_instruction() {
        let merqi = site_name_of(
            "You are the assistant on merqi.nl, the public website of Merqi — governed go-to-market autonomy. \
             Merqi runs a company's whole revenue motion.",
        )
        .unwrap();
        assert_eq!(merqi.host, "merqi.nl");
        assert_eq!(merqi.brand.as_deref(), Some("Merqi"));
        assert_eq!(merqi.phrase(), "Merqi (merqi.nl)");

        let rmt = site_name_of(
            "You are the assistant on raisemytickets.com, the public website of RaiseMyTickets — AI ticket \
             intake for internal IT and HR requests.",
        )
        .unwrap();
        assert_eq!(rmt.host, "raisemytickets.com");
        assert_eq!(rmt.brand.as_deref(), Some("RaiseMyTickets"));
        assert_eq!(rmt.phrase(), "RaiseMyTickets (raisemytickets.com)");

        let na = site_name_of(
            "You are the assistant on nonagentic.ai, the personal site of George Dekker. You greet visitors, \
             answer questions about George's work.",
        )
        .unwrap();
        assert_eq!(na.host, "nonagentic.ai");
        assert_eq!(na.brand.as_deref(), Some("George Dekker"));
        assert_eq!(na.phrase(), "George Dekker (nonagentic.ai)");

        // an identity that does not name the site has no name to expand with
        assert!(site_name_of("You are a helpful assistant.").is_none());
        assert!(site_name_of("You are the assistant on the support desk.").is_none());
    }

    #[test]
    fn a_site_deictic_question_is_rewritten_with_the_site_name() {
        let site = SiteName {
            host: "nonagentic.ai".into(),
            brand: Some("Non-Agentic".into()),
        };
        let name = site.phrase();
        for (asked, want) in [
            (
                "What does this site offer?",
                format!("What does {name} offer?"),
            ),
            ("What do you offer?", format!("What do {name} offer?")),
            (
                "What is this website about?",
                format!("What is {name} about?"),
            ),
            (
                "Tell me about this company",
                format!("Tell me about {name}"),
            ),
            (
                "What services do you offer?",
                format!("What services do {name} offer?"),
            ),
            (
                "What can you help me with?",
                format!("What can {name} help me with?"),
            ),
            ("Who are you?", format!("Who are {name}?")),
            ("What do you do?", format!("What do {name} do?")),
            ("Tell me about this site", format!("Tell me about {name}")),
            (
                "What are your opening hours?",
                format!("What are {name} opening hours?"),
            ),
        ] {
            assert_eq!(
                expansion(asked, &site).as_deref(),
                Some(want.as_str()),
                "{asked}"
            );
        }
    }

    #[test]
    fn a_question_with_no_site_reference_is_never_expanded() {
        let site = SiteName {
            host: "nonagentic.ai".into(),
            brand: Some("Non-Agentic".into()),
        };
        for asked in [
            "How do I reset my password?",
            "Where is my order?",
            "What is the price of the Growth plan?",
            "Can you cancel my subscription?",
            "My parcel arrived damaged",
            "What does Conveyor do?",
        ] {
            assert_eq!(expansion(asked, &site), None, "{asked}");
        }
    }

    #[test]
    fn a_non_english_site_deictic_question_is_rewritten_with_the_site_name() {
        let site = SiteName {
            host: "merqi.nl".into(),
            brand: Some("Merqi".into()),
        };
        let name = site.phrase();
        for (asked, want) in [
            // Dutch
            ("Wat biedt deze site aan?", "Wat biedt {n} aan?"),
            ("Wat doen jullie?", "wat doet {n}?"),
            ("Wie zijn jullie?", "wie is {n}?"),
            ("Wat kun je doen?", "Wat kun {n} doen?"),
            ("Wat is dit voor bedrijf?", "wat is {n}?"),
            // German
            ("Was bietet diese Seite an?", "Was bietet {n} an?"),
            ("Wer seid ihr?", "wer ist {n}?"),
            ("Was macht ihr?", "was macht {n}?"),
            ("Was könnt ihr?", "was kann {n}?"),
            // French
            ("Que propose ce site ?", "Que propose {n} ?"),
            ("Que faites-vous ?", "que fait {n} ?"),
            ("Qui êtes-vous ?", "qui est {n} ?"),
            // Spanish
            ("¿Qué ofrece este sitio?", "¿Qué ofrece {n}?"),
            ("¿Qué hacen?", "¿qué hace {n}?"),
            ("¿Quiénes son?", "¿quién es {n}?"),
            // Polish
            ("Co oferuje ta strona?", "Co oferuje {n}?"),
            ("Czym się zajmujecie?", "czym się zajmuje {n}?"),
            ("Kim jesteście?", "kim jest {n}?"),
            // Russian
            ("Что предлагает этот сайт?", "что предлагает {n}?"),
            ("Кто вы?", "кто {n}?"),
            // Arabic
            ("ماذا يقدم هذا الموقع؟", "ماذا يقدم {n}؟"),
            ("من أنتم؟", "من هو {n}؟"),
            // Hebrew
            ("מה מציע האתר הזה?", "מה מציע {n}?"),
            ("מי אתם?", "מי הוא {n}?"),
            // Chinese
            ("这个网站提供什么？", "{n} 提供什么？"),
            ("你们是谁？", "{n} 是谁？"),
        ] {
            let want = want.replace("{n}", &name);
            assert_eq!(
                expansion(asked, &site).as_deref(),
                Some(want.as_str()),
                "{asked}"
            );
        }
    }

    #[test]
    fn an_english_generic_question_about_it_or_them_is_anchored_to_the_site() {
        let site = SiteName {
            host: "raisemytickets.com".into(),
            brand: Some("RaiseMyTickets".into()),
        };
        let name = site.phrase();
        for (asked, want) in [
            ("What does it do?", "what does {n} do?"),
            ("What can it do?", "what can {n} do?"),
            ("What does it offer?", "what does {n} offer?"),
            ("How does it work?", "how does {n} work?"),
            ("Who is it for?", "who is {n} for?"),
            ("Is it right for my team?", "is {n} right for my team?"),
            ("Is it right for me?", "is {n} right for me?"),
            ("How do I contact them?", "how do i contact {n}?"),
            ("Tell me about the platform", "tell me about {n}"),
            (
                "What is the platform architecture?",
                "what is the {n} architecture?",
            ),
            ("How does the platform work?", "how does {n} work?"),
            (
                "What ticketing systems do you integrate with?",
                "what ticketing systems do {n} integrate with?",
            ),
            ("What is the API?", "what is the {n} api?"),
            ("How do I contact you?", "how do i contact {n}?"),
        ] {
            let want = want.replace("{n}", &name);
            assert_eq!(
                expansion(asked, &site).as_deref(),
                Some(want.as_str()),
                "{asked}"
            );
        }
    }

    #[test]
    fn a_generic_price_question_asks_how_the_pricing_works() {
        let acme = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        for asked in [
            "How much does it cost?",
            "What does it cost?",
            "What is the price?",
            "What are the prices?",
            "What is the cost?",
            "How does pricing work?",
        ] {
            assert_eq!(
                expansion(asked, &acme).as_deref(),
                Some("how does the pricing of Acme work?"),
                "{asked}"
            );
        }
        // a site with no brand is named by its host
        let host_only = SiteName {
            host: "example.test".into(),
            brand: None,
        };
        assert_eq!(
            expansion("How much does it cost?", &host_only).as_deref(),
            Some("how does the pricing of example.test work?")
        );
    }

    #[test]
    fn a_generic_price_question_is_rewritten_in_its_own_language() {
        let site = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        for (asked, want) in [
            ("Wat kost het?", "Hoe werkt de prijsstelling van Acme?"),
            (
                "Was kostet das?",
                "Wie funktioniert die Preisgestaltung von Acme?",
            ),
            (
                "Combien ça coûte ?",
                "Comment fonctionne la tarification de Acme ?",
            ),
            ("¿Cuánto cuesta?", "¿Cómo funcionan los precios de Acme?"),
            ("Ile to kosztuje?", "Jak działa cennik Acme?"),
            ("Сколько это стоит?", "Какие цены у Acme?"),
            ("كم يكلف؟", "كيف يعمل تسعير Acme؟"),
            ("כמה זה עולה?", "איך עובד התמחור של Acme?"),
            ("多少钱？", "Acme 的定价是怎样的？"),
            // case, spacing, a missing question mark, greetings and filler do not change the question
            (
                "Hoi, wat kost het alstublieft?",
                "Hoe werkt de prijsstelling van Acme?",
            ),
            (
                "Bonjour, combien ça coûte, s’il vous plaît ?",
                "Comment fonctionne la tarification de Acme ?",
            ),
            (
                "Hola, ¿cuánto cuesta, por favor?",
                "¿Cómo funcionan los precios de Acme?",
            ),
            ("请问多少钱？", "Acme 的定价是怎样的？"),
            ("  WAT  KOST HET", "Hoe werkt de prijsstelling van Acme?"),
            (
                "Hi, how much does it cost?",
                "how does the pricing of Acme work?",
            ),
            (
                "Guten Tag! Was kostet das?",
                "Wie funktioniert die Preisgestaltung von Acme?",
            ),
            ("你好，多少钱？", "Acme 的定价是怎样的？"),
            // a general qualifier stays in the question
            (
                "Wat kost het per gebruiker?",
                "Hoe werkt de prijsstelling van Acme per gebruiker?",
            ),
            (
                "Was kostet das für ein kleines Team?",
                "Wie funktioniert die Preisgestaltung von Acme für ein kleines team?",
            ),
            (
                "Combien ça coûte par utilisateur ?",
                "Comment fonctionne la tarification de Acme par utilisateur ?",
            ),
            (
                "¿Cuánto cuesta al mes?",
                "¿Cómo funcionan los precios de Acme al mes?",
            ),
            ("كم يكلف لكل مستخدم؟", "كيف يعمل تسعير Acme لكل مستخدم؟"),
            ("كم يكلف شهرياً؟", "كيف يعمل تسعير Acme شهرياً؟"),
            ("כמה זה עולה לחודש?", "איך עובד התמחור של Acme לחודש?"),
        ] {
            assert_eq!(expansion(asked, &site).as_deref(), Some(want), "{asked}");
        }
    }

    #[test]
    fn a_question_about_reaching_the_site_names_the_site() {
        let site = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        for (asked, want) in [
            (
                "How can I get in touch?",
                "how can i contact Acme (example.test)?",
            ),
            (
                "How do I request early access?",
                "how do i request early access to Acme?",
            ),
        ] {
            assert_eq!(expansion(asked, &site).as_deref(), Some(want), "{asked}");
        }
        for asked in [
            "How can I get in touch with the driver of my parcel?",
            "How do I request early access to my salary?",
            "How does the diagnostic work?",
        ] {
            assert_eq!(expansion(asked, &site), None, "{asked}");
        }
    }

    #[test]
    fn a_price_question_with_a_general_qualifier_is_rewritten_with_it() {
        let site = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        for tail in [
            "for a small team",
            "for a company",
            "for our company",
            "per user",
            "per month",
            "per user per month",
            "for 50 people",
        ] {
            assert_eq!(
                expansion(&format!("How much does it cost {tail}?"), &site),
                Some(format!("how does the pricing of Acme work {tail}?")),
                "{tail}"
            );
        }
    }

    #[test]
    fn a_price_question_about_a_purchase_or_an_earlier_topic_is_not_rewritten() {
        let site = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        for asked in [
            "How much is it?",
            "And how much is it, please?",
            "Wat kost dit?",
            "What does my ticket cost?",
            "How much does my ticket cost?",
            "How much does it cost to ship my parcel?",
            "How much does it cost for my ticket?",
            "How much does it cost per order?",
            "How much does it cost for 3 tickets?",
            "How much does it cost for a small team to return an order?",
            "Where is my parcel and what does it cost?",
            "Wat kost mijn ticket?",
            "Wat kost het ticket?",
            "Was kostet mein Ticket?",
            "Was kostet das Ticket?",
            "Was kostet das für mein Ticket?",
            "Combien coûte mon billet ?",
            "Combien ça coûte de changer mon billet ?",
            "¿Cuánto cuesta mi billete?",
            "Ile kosztuje mój bilet?",
            "Сколько стоит мой билет?",
            "كم يكلف تذكرتي؟",
            "כמה עולה הכרטיס שלי?",
            "我的票多少钱？",
        ] {
            assert_eq!(expansion(asked, &site), None, "{asked}");
        }
    }

    /// Everything the previous English forms rewrote is still rewritten, except a question that names a purchase and
    /// "how much is it?", which points at an earlier topic.
    #[test]
    fn a_price_question_rewritten_before_is_still_rewritten() {
        let site = SiteName {
            host: "example.test".into(),
            brand: Some("Acme".into()),
        };
        let before = [
            "how much does it cost",
            "what does it cost",
            "what is the price?",
            "what are the prices?",
            "what is the cost?",
        ];
        let around = [
            ("", ""),
            ("Hi there, ", ""),
            ("Good morning, ", ""),
            ("So ", ""),
            ("Hello! I like this. ", ""),
            ("We are a bakery with two shops, ", ""),
            ("", " Thanks!"),
        ];
        for form in before {
            for (open, close) in around {
                let asked = format!("{open}{form}{close}");
                let got = expansion(&asked, &site).unwrap_or_default();
                assert!(got.contains("the pricing of Acme work"), "{asked} -> {got}");
            }
        }
        for form in ["How much does it cost", "What does it cost"] {
            for tail in [
                ", please?",
                " for a large team?",
                " for a startup?",
                " for a team of 10?",
                " for 1,000 users?",
                " for my school?",
                " per month per user?",
                " monthly?",
                " to get started?",
                " if we are with three people?",
            ] {
                let asked = format!("{form}{tail}");
                let got = expansion(&asked, &site).unwrap_or_default();
                assert!(got.contains("the pricing of Acme work"), "{asked} -> {got}");
            }
            for purchase in PURCHASES {
                let asked = format!("{form} for the {purchase}?");
                assert_eq!(expansion(&asked, &site), None, "{asked}");
            }
        }
        // what surrounds the form stays in the question
        assert_eq!(
            expansion("How much does it cost for 1,000 users?", &site).as_deref(),
            Some("how does the pricing of Acme work for 1,000 users?")
        );
    }

    #[test]
    fn a_non_english_task_question_is_not_expanded() {
        let site = SiteName {
            host: "merqi.nl".into(),
            brand: Some("Merqi".into()),
        };
        for asked in [
            "Wat is mijn bestelling?",
            "Waar is mijn pakket?",
            "Wie ist mein Paket?",
            "Wo ist meine Bestellung?",
            "Comment annuler ma commande ?",
            "Où est mon colis ?",
            "¿Dónde está mi pedido?",
            "¿Cómo cancelo mi suscripción?",
            "Gdzie jest moje zamówienie?",
            "Jak anulować subskrypcję?",
            "Где мой заказ?",
            "Как отменить подписку?",
            "أين طلبي؟",
            "كيف ألغي اشتراكي؟",
            "איפה ההזמנה שלי?",
            "我的订单在哪里？",
        ] {
            assert_eq!(expansion(asked, &site), None, "{asked}");
        }
    }

    #[test]
    fn the_expansion_folds_case_for_non_ascii_scripts() {
        let site = SiteName {
            host: "merqi.nl".into(),
            brand: Some("Merqi".into()),
        };
        let name = site.phrase();
        assert_eq!(
            expansion("WAS BIETET DIESE SEITE AN?", &site).as_deref(),
            Some(format!("WAS BIETET {name} AN?").as_str())
        );
        assert_eq!(
            expansion("ЧТО ПРЕДЛАГАЕТ ЭТОТ САЙТ?", &site).as_deref(),
            Some(format!("что предлагает {name}?").as_str())
        );
    }

    #[test]
    fn a_word_inside_another_word_is_not_replaced() {
        let site = SiteName {
            host: "merqi.nl".into(),
            brand: Some("Merqi".into()),
        };
        // "you" inside "young" / "your" inside "four" must not match
        let got = expansion("Is this site for young teams of four?", &site).unwrap();
        assert_eq!(got, "Is Merqi (merqi.nl) for young teams of four?");
    }
}
