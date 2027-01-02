/* nonagentic web chat widget. No dependencies.
 * Embed: <script src="https://chat.nonagentic.ai/webchat/widget.js" data-widget="wk_..." async></script>
 * (`data-widget-key` and `data-key` are read too.)
 * The conversation lives in this tab's sessionStorage; each message sends the recent turns.
 * B13: before the first message the widget opens a session (POST /api/webchat/sessions) and sends its token as a
 * Bearer; the answer also carries the widget's display (title, greeting, colour). A message refused with 503 or lost
 * to the network is resent with the SAME message_id, so the edge and agent-api dedupe it.
 * B14: a binding with Turnstile answers the session POST with 428 {site_key}; the widget then loads Cloudflare's
 * api.js once, renders the challenge (action `webchat`) in the panel and retries with the token.
 * With a stored conversation (B12: the edge answered JSON with conversation_id + token), later messages (a person's
 * replies, notices, the CSAT question) arrive over the SSE stream /api/webchat/conversations/{id}/events. The stream
 * is read with fetch (webchat_stream_client.js), so a 429 honors Retry-After with bounded exponential backoff and a
 * reconnect sends its last event id back instead of tight-looping like an EventSource.
 * B7 known customer: a tenant's logged-in site hands the widget a short-lived signed assertion for the signed-in
 * customer, either from `window.nonagenticChat.identity()` (a function returning a promise of the assertion string or
 * null, set BEFORE this script) or from `data-identity-url` (GET with cookies, answers {assertion}). It is asked for
 * once per session open and sent in the session POST; it is never stored (not in sessionStorage, not in the state).
 * A refused assertion (401 assertion_*) is asked for once more; a second refusal opens an anonymous session and shows
 * a "Sign in" button (the binding's sign_in_url). `window.nonagenticChat.reset({identify})` drops the session and the
 * conversation and opens a fresh anonymous one (`identify: true` asks the host again); a `sign_in` event from the
 * agent shows the same button.
 * Message text is only ever set with textContent: answers render a small markdown subset (headings, paragraphs, lists,
 * tables, code blocks, quotes, rules, **bold**, *italic*, ~~strike~~, `code`, https links) through webchat_markdown.js,
 * built from DOM nodes, never parsed as HTML.
 * SW-9 attachments: as soon as a session exists a paperclip attaches up to 3 photos or PDFs. Before the conversation
 * exists (the customer's first message creates it) a picked file waits as a chip; the first message goes out as typed,
 * then the waiting files upload into the new conversation and follow as a message of their own (a photo sent first
 * thing needs no extra step). Once the conversation exists they attach to the next message. If the admin turns customer
 * files off, the paperclip disappears at the first refusal (422 attachments_off) and, after a reload, from the history
 * read. A HEIC or large photo is converted to JPEG (canvas, 4096 px, quality 0.85) when the browser can decode it, else sent as
 * is (the server re-encodes and refuses what it cannot). Files go to POST /api/webchat/attachments with the session as
 * a Bearer (progress, cancel), the message carries their ids. Received and sent files are fetched with the same proof
 * into blob: URLs (no token ever sits in an <img src>): images show as thumbnails that open the full image, a PDF as a
 * chip that downloads. Bytes are never stored by the widget. */
(function () {
  "use strict";

  var DEFAULT_BASE = "__WEBCHAT_PUBLIC_URL__";
  var SEND_LAST = 20;
  var KEEP = 40;
  var MAX_CHARS = 2000;

  var script = document.currentScript || document.querySelector('script[src*="/webchat/widget.js"]');
  if (!script) return;
  var key =
    script.getAttribute("data-widget") || script.getAttribute("data-widget-key") || script.getAttribute("data-key") || "";
  if (!/^wk_[a-z2-7]{24}$/.test(key)) {
    if (window.console) console.warn("web chat: missing or malformed data-widget");
    return;
  }
  if (document.querySelector('[data-nonagentic-webchat="' + key + '"]')) return;

  var base = DEFAULT_BASE;
  try {
    if (script.src) base = new URL(script.src, window.location.href).origin;
  } catch (e) {
    base = DEFAULT_BASE;
  }
  var API = base + "/api/webchat/messages";
  var SESSIONS = base + "/api/webchat/sessions";
  var TURNSTILE_JS = "https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit";
  var STORE = "nonagentic-webchat:" + key;
  var IDENTITY_URL = script.getAttribute("data-identity-url") || "";
  var MAX_ASSERTION = 2048;
  /* `data-attr` (or `data-open-attr`) overrides the primary opener attribute; `.cb-open` stays bound as the
     legacy hook. A plain attribute name is wrapped as `[name]`; a simple attribute/class/id selector is kept. */
  var OPEN_SELECTOR = (function () {
    var raw = (script.getAttribute("data-attr") || script.getAttribute("data-open-attr") || "").trim();
    if (!raw) return "[data-open-chat], .cb-open";
    var primary = "";
    if (/^[A-Za-z][A-Za-z0-9_-]*$/.test(raw)) primary = "[" + raw + "]";
    else if (/^\[[A-Za-z][A-Za-z0-9_-]*\]$/.test(raw)) primary = raw;
    else if (/^[.#][A-Za-z_][A-Za-z0-9_-]*$/.test(raw)) primary = raw;
    return primary ? primary + ", .cb-open" : "[data-open-chat], .cb-open";
  })();
  var ATTACH_URL = base + "/api/webchat/attachments";
  var ACCEPT = "image/jpeg,image/png,image/webp,application/pdf,image/heic,image/heif";
  var MAX_FILES = 3;
  var MAX_FILE_BYTES = 10 * 1024 * 1024;
  var CONVERT_ABOVE = 2 * 1024 * 1024;
  var MAX_SIDE = 4096;
  var JPEG_QUALITY = 0.85;
  var SHOWN_TYPES = { "image/jpeg": 1, "image/png": 1, "image/webp": 1, "application/pdf": 1 };
  /* Attachment refusal reasons map to localized catalog entries (defined below); the getters resolve per locale. */
  var REFUSAL_KEYS = {
    unsupported_type: "refuseUnsupportedType",
    too_large: "refuseTooLarge",
    payload_too_large: "refuseTooLarge",
    too_many_pixels: "refuseTooManyPixels",
    animated: "refuseAnimated",
    malformed_image: "refuseMalformedImage",
    malformed_pdf: "refuseMalformedPdf",
    active_pdf: "refuseActivePdf",
    encrypted_pdf: "refuseEncryptedPdf",
    attachments_off: "refuseAttachmentsOff",
    quota: "refuseQuota",
    attachment_quota: "refuseQuota",
    malware: "refuseMalware",
    scan_unavailable: "refuseScanUnavailable",
    storage_unavailable: "refuseScanUnavailable",
    rate_limited: "refuseRateLimited"
  };
  var REFUSALS = {};
  for (var refusalKey in REFUSAL_KEYS) {
    if (Object.prototype.hasOwnProperty.call(REFUSAL_KEYS, refusalKey)) {
      (function (reason, catalogKey) {
        Object.defineProperty(REFUSALS, reason, {
          enumerable: true,
          get: function () {
            return t(catalogKey);
          }
        });
      })(refusalKey, REFUSAL_KEYS[refusalKey]);
    }
  }

  /* ---- locale + chrome ------------------------------------------------------------------------------------------
     Runtime chrome in the 10 supported locales (en, nl, pl, fr, es, de, ar, he, zh, ru). The en table is the
     reference; nl/de/fr/es/pl/ar/he wording follows the merqi-site runtime catalog (dist/chat-widget.js) where a
     matching string exists; the zh and ru tables and the remaining strings are authored here. `t(key, vars)`
     falls back to English per key so a missing entry never leaves a blank label. */
  var SUPPORTED = { en: 1, nl: 1, pl: 1, fr: 1, es: 1, de: 1, ar: 1, he: 1, zh: 1, ru: 1 };
  var RTL = { ar: 1, he: 1 };
  var CATALOG = {
    en: {
      openChat: "Open chat",
      closeChat: "Close chat",
      chatWithUs: "Chat with us",
      messages: "Messages",
      typing: "The assistant is typing",
      message: "Message",
      placeholder: "Type a message",
      send: "Send",
      sendMessage: "Send message",
      attach: "Attach a photo or PDF",
      filesToSend: "Files to send",
      sources: "Sources",
      rateConversation: "Rate this conversation from 1 to 5",
      rateOf: "Rate {n} of 5",
      empty: "Ask us anything.",
      suggested: "Suggested questions",
      welcomeBack: "Hi {name}, welcome back.",
      signIn: "Sign in",
      signInText: "Please sign in to continue.",
      disclosure: "You are chatting with an AI assistant. Ask for a person at any time.",
      retry: "Try again",
      rateLimitedWait: "Too many requests. Please wait {seconds} seconds and try again.",
      handover: "Handover notice: ",
      handoverEta: "Expected reply within about {minutes} minutes.",
      waitForFile: "Please wait for your file to finish uploading.",
      writeFirst: "Write your message first. Your file is sent right after it.",
      maxFiles: "You can attach up to {n} files to one message.",
      attachSoon: "You can attach files in a moment",
      fileOpenFailed: "That file could not be opened. Please try again.",
      attached: "Attached {name}",
      verified: "Verified",
      verifyPrompt: "Please complete the verification to start the chat.",
      errRateLimited: "Please wait a moment before sending another message.",
      errNotAvailable: "The assistant is not available right now.",
      errTimeout: "That took too long. Please try again.",
      errPaused: "This chat is paused for a while. Please try again later.",
      errVerify: "We could not verify this browser. Send your message to try again.",
      errUnreachable: "We could not reach the chat. Please send your message again.",
      errGeneric: "Sorry, something went wrong. Please try again.",
      sessionEnded: "Your chat session has ended. Please send a new message to continue.",
      fileSendFailed: "That file could not be sent. Please try again."
    },
    nl: {
      openChat: "Chat openen",
      closeChat: "Chat sluiten",
      chatWithUs: "Chat met ons",
      messages: "Berichten",
      typing: "De assistent is aan het typen",
      message: "Bericht",
      placeholder: "Typ een bericht",
      send: "Verzenden",
      sendMessage: "Bericht verzenden",
      attach: "Foto of pdf toevoegen",
      filesToSend: "Bestanden om te verzenden",
      sources: "Bronnen",
      rateConversation: "Beoordeel dit gesprek van 1 tot 5",
      rateOf: "Beoordeel {n} van 5",
      empty: "Stel ons gerust een vraag.",
      suggested: "Voorgestelde vragen",
      welcomeBack: "Hoi {name}, welkom terug.",
      signIn: "Inloggen",
      signInText: "Log in om verder te gaan.",
      disclosure: "U chat met een AI-assistent. Vraag op elk moment om een medewerker.",
      retry: "Opnieuw proberen",
      rateLimitedWait: "Te veel verzoeken. Probeer het over {seconds} seconden opnieuw.",
      handover: "Overdracht: ",
      handoverEta: "Verwacht antwoord binnen ongeveer {minutes} minuten.",
      waitForFile: "Even geduld terwijl je bestand wordt geüpload.",
      writeFirst: "Schrijf eerst je bericht. Je bestand wordt daarna direct verzonden.",
      maxFiles: "Je kunt maximaal {n} bestanden aan één bericht toevoegen.",
      attachSoon: "Je kunt zo bestanden toevoegen",
      fileOpenFailed: "Dat bestand kon niet worden geopend. Probeer het opnieuw.",
      attached: "{name} toegevoegd",
      verified: "Geverifieerd",
      verifyPrompt: "Voltooi de verificatie om de chat te starten.",
      errRateLimited: "Wacht alsjeblieft even voordat je nog een bericht stuurt.",
      errNotAvailable: "De assistent is momenteel niet beschikbaar.",
      errTimeout: "Dat duurde te lang. Probeer het opnieuw.",
      errPaused: "Deze chat is tijdelijk gepauzeerd. Probeer het later opnieuw.",
      errVerify: "We konden deze browser niet verifiëren. Stuur je bericht om het opnieuw te proberen.",
      errUnreachable: "We konden de chat niet bereiken. Stuur je bericht opnieuw.",
      errGeneric: "Er is iets misgegaan. Probeer het opnieuw.",
      sessionEnded: "Je chatsessie is beëindigd. Stuur een nieuw bericht om verder te gaan.",
      fileSendFailed: "Dat bestand kon niet worden verzonden. Probeer het opnieuw."
    },
    pl: {
      openChat: "Otwórz czat",
      closeChat: "Zamknij czat",
      chatWithUs: "Porozmawiaj z nami",
      messages: "Wiadomości",
      typing: "Asystent pisze",
      message: "Wiadomość",
      placeholder: "Napisz wiadomość",
      send: "Wyślij",
      sendMessage: "Wyślij wiadomość",
      attach: "Dołącz zdjęcie lub PDF",
      filesToSend: "Pliki do wysłania",
      sources: "Źródła",
      rateConversation: "Oceń tę rozmowę od 1 do 5",
      rateOf: "Oceń {n} z 5",
      empty: "Zapytaj nas o cokolwiek.",
      suggested: "Sugerowane pytania",
      welcomeBack: "Cześć {name}, witaj ponownie.",
      signIn: "Zaloguj się",
      signInText: "Zaloguj się, aby kontynuować.",
      disclosure: "Rozmawiasz z asystentem AI. W każdej chwili możesz poprosić o osobę.",
      retry: "Spróbuj ponownie",
      rateLimitedWait: "Zbyt wiele żądań. Spróbuj ponownie za {seconds} s.",
      handover: "Przekazanie: ",
      handoverEta: "Odpowiedź w ciągu około {minutes} min.",
      waitForFile: "Poczekaj, aż plik zostanie przesłany.",
      writeFirst: "Najpierw napisz wiadomość. Plik zostanie wysłany zaraz po niej.",
      maxFiles: "Możesz dołączyć maksymalnie {n} pliki do jednej wiadomości.",
      attachSoon: "Za chwilę możesz dołączyć pliki",
      fileOpenFailed: "Nie udało się otworzyć tego pliku. Spróbuj ponownie.",
      attached: "Dołączono {name}",
      verified: "Zweryfikowano",
      verifyPrompt: "Dokończ weryfikację, aby rozpocząć czat.",
      errRateLimited: "Poczekaj chwilę przed wysłaniem kolejnej wiadomości.",
      errNotAvailable: "Asystent jest teraz niedostępny.",
      errTimeout: "To trwało zbyt długo. Spróbuj ponownie.",
      errPaused: "Ten czat jest chwilowo wstrzymany. Spróbuj ponownie później.",
      errVerify: "Nie udało się zweryfikować tej przeglądarki. Wyślij wiadomość, aby spróbować ponownie.",
      errUnreachable: "Nie udało się połączyć z czatem. Wyślij wiadomość ponownie.",
      errGeneric: "Przepraszamy, coś poszło nie tak. Spróbuj ponownie.",
      sessionEnded: "Twoja sesja czatu wygasła. Wyślij nową wiadomość, aby kontynuować.",
      fileSendFailed: "Nie udało się wysłać tego pliku. Spróbuj ponownie."
    },
    fr: {
      openChat: "Ouvrir le chat",
      closeChat: "Fermer le chat",
      chatWithUs: "Discutez avec nous",
      messages: "Messages",
      typing: "L'assistant écrit",
      message: "Message",
      placeholder: "Écrivez un message",
      send: "Envoyer",
      sendMessage: "Envoyer le message",
      attach: "Joindre une photo ou un PDF",
      filesToSend: "Fichiers à envoyer",
      sources: "Sources",
      rateConversation: "Notez cette conversation de 1 à 5",
      rateOf: "Notez {n} sur 5",
      empty: "Posez-nous vos questions.",
      suggested: "Questions suggérées",
      welcomeBack: "Bonjour {name}, bon retour.",
      signIn: "Se connecter",
      signInText: "Connectez-vous pour continuer.",
      disclosure: "Vous dialoguez avec un assistant IA. Demandez une personne à tout moment.",
      retry: "Réessayer",
      rateLimitedWait: "Trop de requêtes. Veuillez réessayer dans {seconds} secondes.",
      handover: "Transfert : ",
      handoverEta: "Réponse attendue sous environ {minutes} minutes.",
      waitForFile: "Veuillez attendre la fin de l'envoi de votre fichier.",
      writeFirst: "Écrivez d'abord votre message. Votre fichier sera envoyé juste après.",
      maxFiles: "Vous pouvez joindre jusqu'à {n} fichiers à un message.",
      attachSoon: "Vous pourrez joindre des fichiers dans un instant",
      fileOpenFailed: "Impossible d'ouvrir ce fichier. Veuillez réessayer.",
      attached: "{name} joint",
      verified: "Vérifié",
      verifyPrompt: "Veuillez terminer la vérification pour démarrer le chat.",
      errRateLimited: "Veuillez patienter un instant avant d'envoyer un autre message.",
      errNotAvailable: "L'assistant n'est pas disponible pour le moment.",
      errTimeout: "Cela a pris trop de temps. Veuillez réessayer.",
      errPaused: "Ce chat est en pause pour le moment. Veuillez réessayer plus tard.",
      errVerify: "Nous n'avons pas pu vérifier ce navigateur. Envoyez votre message pour réessayer.",
      errUnreachable: "Impossible de joindre le chat. Veuillez envoyer votre message à nouveau.",
      errGeneric: "Désolé, une erreur s'est produite. Veuillez réessayer.",
      sessionEnded: "Votre session de chat a expiré. Envoyez un nouveau message pour continuer.",
      fileSendFailed: "Ce fichier n'a pas pu être envoyé. Veuillez réessayer."
    },
    es: {
      openChat: "Abrir chat",
      closeChat: "Cerrar chat",
      chatWithUs: "Chatea con nosotros",
      messages: "Mensajes",
      typing: "El asistente está escribiendo",
      message: "Mensaje",
      placeholder: "Escribe un mensaje",
      send: "Enviar",
      sendMessage: "Enviar mensaje",
      attach: "Adjuntar una foto o PDF",
      filesToSend: "Archivos para enviar",
      sources: "Fuentes",
      rateConversation: "Valora esta conversación del 1 al 5",
      rateOf: "Valora con {n} de 5",
      empty: "Pregúntanos lo que quieras.",
      suggested: "Preguntas sugeridas",
      welcomeBack: "Hola {name}, bienvenido de nuevo.",
      signIn: "Iniciar sesión",
      signInText: "Inicia sesión para continuar.",
      disclosure: "Estás hablando con un asistente de IA. Pide una persona en cualquier momento.",
      retry: "Intentar de nuevo",
      rateLimitedWait: "Demasiadas solicitudes. Inténtalo de nuevo en {seconds} segundos.",
      handover: "Aviso de transferencia: ",
      handoverEta: "Respuesta prevista en unos {minutes} minutos.",
      waitForFile: "Espera a que termine de subirse tu archivo.",
      writeFirst: "Escribe primero tu mensaje. Tu archivo se enviará justo después.",
      maxFiles: "Puedes adjuntar hasta {n} archivos a un mensaje.",
      attachSoon: "Podrás adjuntar archivos en un momento",
      fileOpenFailed: "No se pudo abrir ese archivo. Inténtalo de nuevo.",
      attached: "{name} adjuntado",
      verified: "Verificado",
      verifyPrompt: "Completa la verificación para iniciar el chat.",
      errRateLimited: "Espera un momento antes de enviar otro mensaje.",
      errNotAvailable: "El asistente no está disponible ahora mismo.",
      errTimeout: "Tardó demasiado. Inténtalo de nuevo.",
      errPaused: "Este chat está en pausa por un tiempo. Inténtalo más tarde.",
      errVerify: "No pudimos verificar este navegador. Envía tu mensaje para intentarlo de nuevo.",
      errUnreachable: "No pudimos comunicarnos con el chat. Vuelve a enviar tu mensaje.",
      errGeneric: "Lo sentimos, algo salió mal. Inténtalo de nuevo.",
      sessionEnded: "Tu sesión de chat ha terminado. Envía un mensaje nuevo para continuar.",
      fileSendFailed: "No se pudo enviar ese archivo. Inténtalo de nuevo."
    },
    de: {
      openChat: "Chat öffnen",
      closeChat: "Chat schließen",
      chatWithUs: "Chatte mit uns",
      messages: "Nachrichten",
      typing: "Der Assistent tippt",
      message: "Nachricht",
      placeholder: "Nachricht eingeben",
      send: "Senden",
      sendMessage: "Nachricht senden",
      attach: "Foto oder PDF anhängen",
      filesToSend: "Dateien zum Senden",
      sources: "Quellen",
      rateConversation: "Bewerte dieses Gespräch von 1 bis 5",
      rateOf: "Bewerte mit {n} von 5",
      empty: "Frag uns alles.",
      suggested: "Vorgeschlagene Fragen",
      welcomeBack: "Hallo {name}, willkommen zurück.",
      signIn: "Anmelden",
      signInText: "Bitte melde dich an, um fortzufahren.",
      disclosure: "Sie chatten mit einem KI-Assistenten. Sie können jederzeit nach einer Person fragen.",
      retry: "Erneut versuchen",
      rateLimitedWait: "Zu viele Anfragen. Bitte versuche es in {seconds} Sekunden erneut.",
      handover: "Übergabehinweis: ",
      handoverEta: "Antwort voraussichtlich innerhalb von etwa {minutes} Minuten.",
      waitForFile: "Bitte warte, bis deine Datei hochgeladen ist.",
      writeFirst: "Schreibe zuerst deine Nachricht. Deine Datei wird direkt danach gesendet.",
      maxFiles: "Du kannst bis zu {n} Dateien an eine Nachricht anhängen.",
      attachSoon: "Du kannst gleich Dateien anhängen",
      fileOpenFailed: "Diese Datei konnte nicht geöffnet werden. Bitte versuche es erneut.",
      attached: "{name} angehängt",
      verified: "Verifiziert",
      verifyPrompt: "Bitte schließe die Verifizierung ab, um den Chat zu starten.",
      errRateLimited: "Bitte warte einen Moment, bevor du eine weitere Nachricht sendest.",
      errNotAvailable: "Der Assistent ist gerade nicht verfügbar.",
      errTimeout: "Das hat zu lange gedauert. Bitte versuche es erneut.",
      errPaused: "Dieser Chat ist vorübergehend pausiert. Bitte versuche es später erneut.",
      errVerify: "Wir konnten diesen Browser nicht verifizieren. Sende deine Nachricht, um es erneut zu versuchen.",
      errUnreachable: "Wir konnten den Chat nicht erreichen. Bitte sende deine Nachricht erneut.",
      errGeneric: "Entschuldigung, etwas ist schiefgelaufen. Bitte versuche es erneut.",
      sessionEnded: "Deine Chat-Sitzung ist beendet. Bitte sende eine neue Nachricht, um fortzufahren.",
      fileSendFailed: "Diese Datei konnte nicht gesendet werden. Bitte versuche es erneut."
    },
    ar: {
      openChat: "افتح الدردشة",
      closeChat: "إغلاق الدردشة",
      chatWithUs: "تحدث معنا",
      messages: "الرسائل",
      typing: "المساعد يكتب",
      message: "رسالة",
      placeholder: "اكتب رسالة",
      send: "إرسال",
      sendMessage: "إرسال الرسالة",
      attach: "أرفق صورة أو ملف PDF",
      filesToSend: "الملفات للإرسال",
      sources: "المصادر",
      rateConversation: "قيّم هذه المحادثة من 1 إلى 5",
      rateOf: "قيّم {n} من 5",
      empty: "اسألنا أي شيء.",
      suggested: "أسئلة مقترحة",
      welcomeBack: "مرحبًا {name}، أهلاً بعودتك.",
      signIn: "تسجيل الدخول",
      signInText: "يرجى تسجيل الدخول للمتابعة.",
      disclosure: "أنت تتحدث مع مساعد ذكاء اصطناعي. اطلب التحدث مع شخص في أي وقت.",
      retry: "حاول مجددًا",
      rateLimitedWait: "طلبات كثيرة جدًا. يُرجى المحاولة مرة أخرى بعد {seconds} ثانية.",
      handover: "إشعار التحويل: ",
      handoverEta: "من المتوقع الرد خلال نحو {minutes} دقيقة.",
      waitForFile: "يرجى الانتظار حتى ينتهي رفع ملفك.",
      writeFirst: "اكتب رسالتك أولاً. سيُرسل ملفك بعدها مباشرة.",
      maxFiles: "يمكنك إرفاق حتى {n} ملفات برسالة واحدة.",
      attachSoon: "يمكنك إرفاق الملفات بعد لحظات",
      fileOpenFailed: "تعذّر فتح هذا الملف. يُرجى المحاولة مرة أخرى.",
      attached: "تم إرفاق {name}",
      verified: "تم التحقق",
      verifyPrompt: "يرجى إكمال التحقق لبدء الدردشة.",
      errRateLimited: "يرجى الانتظار لحظة قبل إرسال رسالة أخرى.",
      errNotAvailable: "المساعد غير متاح الآن.",
      errTimeout: "استغرق ذلك وقتًا طويلاً. يُرجى المحاولة مرة أخرى.",
      errPaused: "هذه الدردشة متوقفة مؤقتًا. يُرجى المحاولة لاحقًا.",
      errVerify: "تعذّر التحقق من هذا المتصفح. أرسل رسالتك للمحاولة مرة أخرى.",
      errUnreachable: "تعذّر الوصول إلى الدردشة. يُرجى إرسال رسالتك مجددًا.",
      errGeneric: "عذرًا، حدث خطأ ما. يُرجى المحاولة مرة أخرى.",
      sessionEnded: "انتهت جلسة الدردشة. يُرجى إرسال رسالة جديدة للمتابعة.",
      fileSendFailed: "تعذّر إرسال هذا الملف. يُرجى المحاولة مرة أخرى."
    },
    he: {
      openChat: "פתח צ׳אט",
      closeChat: "סגור צ׳אט",
      chatWithUs: "שוחח איתנו",
      messages: "הודעות",
      typing: "העוזר מקליד",
      message: "הודעה",
      placeholder: "כתוב הודעה",
      send: "שלח",
      sendMessage: "שלח הודעה",
      attach: "צרף תמונה או PDF",
      filesToSend: "קבצים לשליחה",
      sources: "מקורות",
      rateConversation: "דרג את השיחה מ-1 עד 5",
      rateOf: "דרג {n} מתוך 5",
      empty: "שאל אותנו כל דבר.",
      suggested: "שאלות מוצעות",
      welcomeBack: "היי {name}, ברוך שובך.",
      signIn: "התחבר",
      signInText: "יש להתחבר כדי להמשיך.",
      disclosure: "אתה משוחח עם עוזר בינה מלאכותית. אפשר לבקש אדם בכל רגע.",
      retry: "נסה שוב",
      rateLimitedWait: "יותר מדי בקשות. נסה שוב בעוד {seconds} שניות.",
      handover: "הודעת העברה: ",
      handoverEta: "תשובה צפויה תוך כ-{minutes} דקות.",
      waitForFile: "המתן עד שהקובץ יסיים להיטען.",
      writeFirst: "כתוב קודם את ההודעה. הקובץ יישלח מיד אחריה.",
      maxFiles: "אפשר לצרף עד {n} קבצים להודעה אחת.",
      attachSoon: "אפשר יהיה לצרף קבצים בעוד רגע",
      fileOpenFailed: "לא ניתן לפתוח את הקובץ. נסה שוב.",
      attached: "צורף {name}",
      verified: "אומת",
      verifyPrompt: "השלם את האימות כדי להתחיל את הצ׳אט.",
      errRateLimited: "המתן רגע לפני שליחת הודעה נוספת.",
      errNotAvailable: "העוזר אינו זמין כרגע.",
      errTimeout: "זה לקח זמן רב מדי. נסה שוב.",
      errPaused: "הצ׳אט מושהה לזמן מה. נסה שוב מאוחר יותר.",
      errVerify: "לא הצלחנו לאמת את הדפדפן. שלח את ההודעה כדי לנסות שוב.",
      errUnreachable: "לא הצלחנו להגיע לצ׳אט. שלח את ההודעה שוב.",
      errGeneric: "מצטערים, משהו השתבש. נסה שוב.",
      sessionEnded: "הפעלת הצ׳אט הסתיימה. שלח הודעה חדשה כדי להמשיך.",
      fileSendFailed: "לא ניתן לשלוח את הקובץ. נסה שוב."
    },
    /* zh and ru authored here (not present in the merqi-site catalog). */
    zh: {
      openChat: "打开聊天",
      closeChat: "关闭聊天",
      chatWithUs: "和我们聊聊",
      messages: "消息",
      typing: "助手正在输入",
      message: "消息",
      placeholder: "输入消息",
      send: "发送",
      sendMessage: "发送消息",
      attach: "添加照片或 PDF",
      filesToSend: "待发送文件",
      sources: "来源",
      rateConversation: "为本次对话评分（1 到 5）",
      rateOf: "评 {n} 分（满分 5 分）",
      empty: "有什么想问的都可以。",
      suggested: "建议问题",
      welcomeBack: "你好 {name}，欢迎回来。",
      signIn: "登录",
      signInText: "请登录后继续。",
      disclosure: "您正在与 AI 助手对话。您可以随时要求转接人工。",
      retry: "重试",
      rateLimitedWait: "请求过多。请在 {seconds} 秒后重试。",
      handover: "转接通知：",
      handoverEta: "预计约 {minutes} 分钟内回复。",
      waitForFile: "请等待文件上传完成。",
      writeFirst: "请先输入消息，您的文件会在消息后立即发送。",
      maxFiles: "每条消息最多可添加 {n} 个文件。",
      attachSoon: "稍后即可添加文件",
      fileOpenFailed: "无法打开该文件。请重试。",
      attached: "已添加 {name}",
      verified: "已验证",
      verifyPrompt: "请完成验证以开始聊天。",
      errRateLimited: "请稍等片刻再发送下一条消息。",
      errNotAvailable: "助手暂时不可用。",
      errTimeout: "等待时间过长。请重试。",
      errPaused: "此聊天已暂停一段时间。请稍后再试。",
      errVerify: "无法验证此浏览器。请发送消息再试一次。",
      errUnreachable: "无法连接到聊天。请重新发送消息。",
      errGeneric: "抱歉，出了点问题。请重试。",
      sessionEnded: "您的聊天会话已结束。请发送新消息继续。",
      fileSendFailed: "无法发送该文件。请重试。"
    },
    ru: {
      openChat: "Открыть чат",
      closeChat: "Закрыть чат",
      chatWithUs: "Чат с нами",
      messages: "Сообщения",
      typing: "Ассистент печатает",
      message: "Сообщение",
      placeholder: "Введите сообщение",
      send: "Отправить",
      sendMessage: "Отправить сообщение",
      attach: "Прикрепить фото или PDF",
      filesToSend: "Файлы к отправке",
      sources: "Источники",
      rateConversation: "Оцените этот разговор от 1 до 5",
      rateOf: "Оценка {n} из 5",
      empty: "Спрашивайте что угодно.",
      suggested: "Предложенные вопросы",
      welcomeBack: "Здравствуйте, {name}, с возвращением.",
      signIn: "Войти",
      signInText: "Войдите, чтобы продолжить.",
      disclosure: "Вы общаетесь с ИИ-ассистентом. В любой момент можно попросить сотрудника.",
      retry: "Попробовать снова",
      rateLimitedWait: "Слишком много запросов. Повторите попытку через {seconds} с.",
      handover: "Уведомление о передаче: ",
      handoverEta: "Ответ ожидается примерно в течение {minutes} мин.",
      waitForFile: "Подождите, пока файл загрузится.",
      writeFirst: "Сначала напишите сообщение. Файл отправится сразу после него.",
      maxFiles: "К одному сообщению можно прикрепить до {n} файлов.",
      attachSoon: "Файлы можно будет прикрепить через мгновение",
      fileOpenFailed: "Не удалось открыть этот файл. Попробуйте снова.",
      attached: "Прикреплено: {name}",
      verified: "Проверено",
      verifyPrompt: "Пройдите проверку, чтобы начать чат.",
      errRateLimited: "Подождите немного перед отправкой следующего сообщения.",
      errNotAvailable: "Ассистент сейчас недоступен.",
      errTimeout: "Это заняло слишком много времени. Попробуйте снова.",
      errPaused: "Этот чат временно приостановлен. Попробуйте позже.",
      errVerify: "Не удалось проверить этот браузер. Отправьте сообщение, чтобы попробовать снова.",
      errUnreachable: "Не удалось связаться с чатом. Отправьте сообщение ещё раз.",
      errGeneric: "Извините, что-то пошло не так. Попробуйте снова.",
      sessionEnded: "Сеанс чата завершён. Отправьте новое сообщение, чтобы продолжить.",
      fileSendFailed: "Не удалось отправить этот файл. Попробуйте снова."
    }
  };

  /* The remaining visible status/aria/refusal strings (attachment refusals, upload chips, queued notices). */
  var CHROME_EXTRA = {
    en: {
      stillWorking: "I'm still working on your answer. Thanks for waiting.",
      refuseUnsupportedType: "That file type is not supported. Please send a photo (JPEG, PNG or WebP) or a PDF.",
      refuseTooLarge: "That file is too big. The limit is 10 MB.",
      refuseTooManyPixels: "That image is too large. Please send a smaller photo.",
      refuseAnimated: "Animated images are not supported. Please send a still photo.",
      refuseMalformedImage: "We could not read that image. Please try another one.",
      refuseMalformedPdf: "We could not read that PDF. Please try another one.",
      refuseActivePdf: "That PDF cannot be accepted because it contains active content. Please send a plain PDF or a photo.",
      refuseEncryptedPdf: "That PDF is password protected. Please remove the password and try again.",
      refuseAttachmentsOff: "Photos and PDFs are turned off for this chat. Please type your message instead.",
      refuseQuota: "We cannot take more files right now. Please try again later.",
      refuseMalware: "This file can't be accepted.",
      refuseScanUnavailable: "We can't accept files right now, please try again later.",
      refuseRateLimited: "You have sent a lot of files. Please wait a while and try again.",
      queuedText: "Your chat was refreshed. Your file is kept and is sent right after your next message.",
      pickedText: "Your file is sent right after your message.",
      uploading: "Uploading {name}",
      removeFile: "Remove {name}",
      cancelUpload: "Cancel upload of {name}",
      openImage: "Open image {name}",
      download: "Download {name}",
      imageLoading: "Loading image",
      imageUnavailable: "Image unavailable",
      sentYou: "Sent you {files}"
    },
    nl: {
      stillWorking: "Ik werk nog aan je antwoord. Bedankt voor het wachten.",
      refuseUnsupportedType: "Dit bestandstype wordt niet ondersteund. Stuur een foto (JPEG, PNG of WebP) of een pdf.",
      refuseTooLarge: "Dit bestand is te groot. De limiet is 10 MB.",
      refuseTooManyPixels: "Die afbeelding is te groot. Stuur een kleinere foto.",
      refuseAnimated: "Geanimeerde afbeeldingen worden niet ondersteund. Stuur een stilstaande foto.",
      refuseMalformedImage: "We konden die afbeelding niet lezen. Probeer een andere.",
      refuseMalformedPdf: "We konden die pdf niet lezen. Probeer een andere.",
      refuseActivePdf: "Die pdf kan niet worden geaccepteerd omdat hij actieve inhoud bevat. Stuur een gewone pdf of een foto.",
      refuseEncryptedPdf: "Die pdf is met een wachtwoord beveiligd. Verwijder het wachtwoord en probeer het opnieuw.",
      refuseAttachmentsOff: "Foto's en pdf's zijn uitgeschakeld voor deze chat. Typ in plaats daarvan je bericht.",
      refuseQuota: "We kunnen nu geen bestanden meer aannemen. Probeer het later opnieuw.",
      refuseMalware: "Dit bestand kan niet worden geaccepteerd.",
      refuseScanUnavailable: "We kunnen nu geen bestanden aannemen, probeer het later opnieuw.",
      refuseRateLimited: "Je hebt veel bestanden verstuurd. Wacht even en probeer het opnieuw.",
      queuedText: "Je chat is vernieuwd. Je bestand is bewaard en wordt direct na je volgende bericht verzonden.",
      pickedText: "Je bestand wordt direct na je bericht verzonden.",
      uploading: "Bezig met uploaden: {name}",
      removeFile: "Verwijder {name}",
      cancelUpload: "Upload annuleren van {name}",
      openImage: "Afbeelding openen: {name}",
      download: "Downloaden: {name}",
      imageLoading: "Afbeelding laden",
      imageUnavailable: "Afbeelding niet beschikbaar",
      sentYou: "Stuurde je {files}"
    },
    pl: {
      stillWorking: "Nadal pracuję nad odpowiedzią. Dziękuję za cierpliwość.",
      refuseUnsupportedType: "Ten typ pliku nie jest obsługiwany. Wyślij zdjęcie (JPEG, PNG lub WebP) albo PDF.",
      refuseTooLarge: "Ten plik jest za duży. Limit to 10 MB.",
      refuseTooManyPixels: "To zdjęcie jest za duże. Wyślij mniejsze zdjęcie.",
      refuseAnimated: "Animowane obrazy nie są obsługiwane. Wyślij zwykłe zdjęcie.",
      refuseMalformedImage: "Nie udało się odczytać tego zdjęcia. Spróbuj innego.",
      refuseMalformedPdf: "Nie udało się odczytać tego PDF-a. Spróbuj innego.",
      refuseActivePdf: "Ten PDF nie może zostać przyjęty, ponieważ zawiera aktywną treść. Wyślij zwykły PDF lub zdjęcie.",
      refuseEncryptedPdf: "Ten PDF jest zabezpieczony hasłem. Usuń hasło i spróbuj ponownie.",
      refuseAttachmentsOff: "Zdjęcia i pliki PDF są wyłączone dla tego czatu. Napisz wiadomość tekstową.",
      refuseQuota: "Nie możemy teraz przyjąć więcej plików. Spróbuj ponownie później.",
      refuseMalware: "Ten plik nie może zostać przyjęty.",
      refuseScanUnavailable: "Nie możemy teraz przyjąć plików, spróbuj ponownie później.",
      refuseRateLimited: "Wysłałeś dużo plików. Poczekaj chwilę i spróbuj ponownie.",
      queuedText: "Czat został odświeżony. Plik jest zachowany i zostanie wysłany zaraz po następnej wiadomości.",
      pickedText: "Plik zostanie wysłany zaraz po Twojej wiadomości.",
      uploading: "Przesyłanie: {name}",
      removeFile: "Usuń {name}",
      cancelUpload: "Anuluj przesyłanie: {name}",
      openImage: "Otwórz obraz: {name}",
      download: "Pobierz {name}",
      imageLoading: "Ładowanie obrazu",
      imageUnavailable: "Obraz niedostępny",
      sentYou: "Wysłał(a) Ci {files}"
    },
    fr: {
      stillWorking: "Je travaille encore sur votre réponse. Merci de patienter.",
      refuseUnsupportedType: "Ce type de fichier n'est pas pris en charge. Envoyez une photo (JPEG, PNG ou WebP) ou un PDF.",
      refuseTooLarge: "Ce fichier est trop volumineux. La limite est de 10 Mo.",
      refuseTooManyPixels: "Cette image est trop grande. Envoyez une photo plus petite.",
      refuseAnimated: "Les images animées ne sont pas prises en charge. Envoyez une photo fixe.",
      refuseMalformedImage: "Nous n'avons pas pu lire cette image. Essayez-en une autre.",
      refuseMalformedPdf: "Nous n'avons pas pu lire ce PDF. Essayez-en un autre.",
      refuseActivePdf: "Ce PDF ne peut pas être accepté car il contient du contenu actif. Envoyez un PDF simple ou une photo.",
      refuseEncryptedPdf: "Ce PDF est protégé par mot de passe. Retirez le mot de passe et réessayez.",
      refuseAttachmentsOff: "Les photos et les PDF sont désactivés pour ce chat. Veuillez saisir votre message.",
      refuseQuota: "Nous ne pouvons pas accepter d'autres fichiers pour le moment. Réessayez plus tard.",
      refuseMalware: "Ce fichier ne peut pas être accepté.",
      refuseScanUnavailable: "Nous ne pouvons pas accepter de fichiers pour le moment, réessayez plus tard.",
      refuseRateLimited: "Vous avez envoyé beaucoup de fichiers. Patientez un peu et réessayez.",
      queuedText: "Votre chat a été actualisé. Votre fichier est conservé et sera envoyé juste après votre prochain message.",
      pickedText: "Votre fichier sera envoyé juste après votre message.",
      uploading: "Envoi de {name}",
      removeFile: "Retirer {name}",
      cancelUpload: "Annuler l'envoi de {name}",
      openImage: "Ouvrir l'image {name}",
      download: "Télécharger {name}",
      imageLoading: "Chargement de l'image",
      imageUnavailable: "Image indisponible",
      sentYou: "Vous a envoyé {files}"
    },
    es: {
      stillWorking: "Sigo preparando tu respuesta. Gracias por esperar.",
      refuseUnsupportedType: "Ese tipo de archivo no es compatible. Envía una foto (JPEG, PNG o WebP) o un PDF.",
      refuseTooLarge: "Ese archivo es demasiado grande. El límite es de 10 MB.",
      refuseTooManyPixels: "Esa imagen es demasiado grande. Envía una foto más pequeña.",
      refuseAnimated: "Las imágenes animadas no son compatibles. Envía una foto fija.",
      refuseMalformedImage: "No pudimos leer esa imagen. Prueba con otra.",
      refuseMalformedPdf: "No pudimos leer ese PDF. Prueba con otro.",
      refuseActivePdf: "Ese PDF no se puede aceptar porque contiene contenido activo. Envía un PDF normal o una foto.",
      refuseEncryptedPdf: "Ese PDF está protegido con contraseña. Quita la contraseña e inténtalo de nuevo.",
      refuseAttachmentsOff: "Las fotos y los PDF están desactivados para este chat. Escribe tu mensaje en su lugar.",
      refuseQuota: "No podemos aceptar más archivos ahora mismo. Inténtalo más tarde.",
      refuseMalware: "No se puede aceptar este archivo.",
      refuseScanUnavailable: "No podemos aceptar archivos ahora mismo; inténtalo más tarde.",
      refuseRateLimited: "Has enviado muchos archivos. Espera un poco e inténtalo de nuevo.",
      queuedText: "Tu chat se actualizó. Tu archivo se conserva y se enviará justo después de tu próximo mensaje.",
      pickedText: "Tu archivo se enviará justo después de tu mensaje.",
      uploading: "Subiendo {name}",
      removeFile: "Quitar {name}",
      cancelUpload: "Cancelar subida de {name}",
      openImage: "Abrir imagen {name}",
      download: "Descargar {name}",
      imageLoading: "Cargando imagen",
      imageUnavailable: "Imagen no disponible",
      sentYou: "Te envió {files}"
    },
    de: {
      stillWorking: "Ich arbeite noch an deiner Antwort. Danke fürs Warten.",
      refuseUnsupportedType: "Dieser Dateityp wird nicht unterstützt. Sende ein Foto (JPEG, PNG oder WebP) oder ein PDF.",
      refuseTooLarge: "Diese Datei ist zu groß. Das Limit liegt bei 10 MB.",
      refuseTooManyPixels: "Dieses Bild ist zu groß. Bitte sende ein kleineres Foto.",
      refuseAnimated: "Animierte Bilder werden nicht unterstützt. Bitte sende ein Standbild.",
      refuseMalformedImage: "Wir konnten dieses Bild nicht lesen. Bitte versuche es mit einem anderen.",
      refuseMalformedPdf: "Wir konnten dieses PDF nicht lesen. Bitte versuche es mit einem anderen.",
      refuseActivePdf: "Dieses PDF kann nicht angenommen werden, da es aktive Inhalte enthält. Sende ein einfaches PDF oder ein Foto.",
      refuseEncryptedPdf: "Dieses PDF ist passwortgeschützt. Bitte entferne das Passwort und versuche es erneut.",
      refuseAttachmentsOff: "Fotos und PDFs sind für diesen Chat deaktiviert. Bitte tippe stattdessen deine Nachricht.",
      refuseQuota: "Wir können gerade keine weiteren Dateien annehmen. Bitte versuche es später erneut.",
      refuseMalware: "Diese Datei kann nicht angenommen werden.",
      refuseScanUnavailable: "Wir können gerade keine Dateien annehmen, bitte versuche es später erneut.",
      refuseRateLimited: "Du hast viele Dateien gesendet. Bitte warte einen Moment und versuche es erneut.",
      queuedText: "Dein Chat wurde neu geladen. Deine Datei bleibt erhalten und wird direkt nach deiner nächsten Nachricht gesendet.",
      pickedText: "Deine Datei wird direkt nach deiner Nachricht gesendet.",
      uploading: "Hochladen: {name}",
      removeFile: "Entfernen: {name}",
      cancelUpload: "Hochladen abbrechen: {name}",
      openImage: "Bild öffnen: {name}",
      download: "Herunterladen: {name}",
      imageLoading: "Bild wird geladen",
      imageUnavailable: "Bild nicht verfügbar",
      sentYou: "Hat dir {files} gesendet"
    },
    ar: {
      stillWorking: "ما زلت أعمل على إجابتك. شكرًا لانتظارك.",
      refuseUnsupportedType: "نوع الملف هذا غير مدعوم. يُرجى إرسال صورة (JPEG أو PNG أو WebP) أو ملف PDF.",
      refuseTooLarge: "هذا الملف كبير جدًا. الحد الأقصى 10 ميغابايت.",
      refuseTooManyPixels: "هذه الصورة كبيرة جدًا. يُرجى إرسال صورة أصغر.",
      refuseAnimated: "الصور المتحركة غير مدعومة. يُرجى إرسال صورة ثابتة.",
      refuseMalformedImage: "تعذّر قراءة هذه الصورة. يُرجى تجربة صورة أخرى.",
      refuseMalformedPdf: "تعذّر قراءة ملف PDF هذا. يُرجى تجربة ملف آخر.",
      refuseActivePdf: "لا يمكن قبول ملف PDF هذا لاحتوائه على محتوى نشط. يُرجى إرسال ملف PDF عادي أو صورة.",
      refuseEncryptedPdf: "ملف PDF هذا محمي بكلمة مرور. يُرجى إزالة كلمة المرور والمحاولة مجددًا.",
      refuseAttachmentsOff: "الصور وملفات PDF معطّلة لهذه الدردشة. يُرجى كتابة رسالتك بدلاً من ذلك.",
      refuseQuota: "لا يمكننا استقبال المزيد من الملفات الآن. يُرجى المحاولة لاحقًا.",
      refuseMalware: "لا يمكن قبول هذا الملف.",
      refuseScanUnavailable: "لا يمكننا قبول الملفات الآن، يُرجى المحاولة لاحقًا.",
      refuseRateLimited: "لقد أرسلت ملفات كثيرة. يُرجى الانتظار قليلاً ثم المحاولة مجددًا.",
      queuedText: "تم تحديث الدردشة. تم الاحتفاظ بملفك وسيُرسل مباشرة بعد رسالتك التالية.",
      pickedText: "سيُرسل ملفك مباشرة بعد رسالتك.",
      uploading: "جارٍ رفع {name}",
      removeFile: "إزالة {name}",
      cancelUpload: "إلغاء رفع {name}",
      openImage: "فتح صورة {name}",
      download: "تنزيل {name}",
      imageLoading: "جارٍ تحميل الصورة",
      imageUnavailable: "الصورة غير متاحة",
      sentYou: "أرسل لك {files}"
    },
    he: {
      stillWorking: "אני עדיין עובד על התשובה שלך. תודה על ההמתנה.",
      refuseUnsupportedType: "סוג הקובץ הזה אינו נתמך. שלח תמונה (JPEG, PNG או WebP) או PDF.",
      refuseTooLarge: "הקובץ הזה גדול מדי. המגבלה היא 10 MB.",
      refuseTooManyPixels: "התמונה הזו גדולה מדי. שלח תמונה קטנה יותר.",
      refuseAnimated: "תמונות מונפשות אינן נתמכות. שלח תמונה סטטית.",
      refuseMalformedImage: "לא הצלחנו לקרוא את התמונה. נסה תמונה אחרת.",
      refuseMalformedPdf: "לא הצלחנו לקרוא את ה-PDF. נסה קובץ אחר.",
      refuseActivePdf: "לא ניתן לקבל את ה-PDF הזה כי הוא מכיל תוכן פעיל. שלח PDF רגיל או תמונה.",
      refuseEncryptedPdf: "ה-PDF הזה מוגן בסיסמה. הסר את הסיסמה ונסה שוב.",
      refuseAttachmentsOff: "תמונות ו-PDF כבויים בצ׳אט הזה. כתוב את ההודעה במקום.",
      refuseQuota: "לא ניתן לקבל עוד קבצים כרגע. נסה שוב מאוחר יותר.",
      refuseMalware: "לא ניתן לקבל את הקובץ הזה.",
      refuseScanUnavailable: "לא ניתן לקבל קבצים כרגע, נסה שוב מאוחר יותר.",
      refuseRateLimited: "שלחת הרבה קבצים. המתן רגע ונסה שוב.",
      queuedText: "הצ׳אט רוענן. הקובץ נשמר ויישלח מיד אחרי ההודעה הבאה שלך.",
      pickedText: "הקובץ יישלח מיד אחרי ההודעה שלך.",
      uploading: "מעלה את {name}",
      removeFile: "הסר את {name}",
      cancelUpload: "בטל העלאה של {name}",
      openImage: "פתח תמונה {name}",
      download: "הורד {name}",
      imageLoading: "טוען תמונה",
      imageUnavailable: "התמונה לא זמינה",
      sentYou: "שלח לך {files}"
    },
    zh: {
      stillWorking: "我还在准备您的回答，感谢您的耐心等待。",
      refuseUnsupportedType: "不支持该文件类型。请发送照片（JPEG、PNG 或 WebP）或 PDF。",
      refuseTooLarge: "该文件太大，上限为 10 MB。",
      refuseTooManyPixels: "该图片太大，请发送较小的照片。",
      refuseAnimated: "不支持动态图片，请发送静态照片。",
      refuseMalformedImage: "无法读取该图片，请换一张试试。",
      refuseMalformedPdf: "无法读取该 PDF，请换一个试试。",
      refuseActivePdf: "该 PDF 含动态内容，无法接收。请发送普通 PDF 或照片。",
      refuseEncryptedPdf: "该 PDF 有密码保护。请移除密码后重试。",
      refuseAttachmentsOff: "此聊天已关闭照片和 PDF 功能，请改为输入消息。",
      refuseQuota: "目前无法接收更多文件，请稍后再试。",
      refuseMalware: "无法接收该文件。",
      refuseScanUnavailable: "目前无法接收文件，请稍后再试。",
      refuseRateLimited: "您发送了太多文件。请稍等片刻后再试。",
      queuedText: "聊天已刷新。您的文件已保留，将在您下一条消息后立即发送。",
      pickedText: "您的文件将在消息后立即发送。",
      uploading: "正在上传 {name}",
      removeFile: "移除 {name}",
      cancelUpload: "取消上传 {name}",
      openImage: "打开图片 {name}",
      download: "下载 {name}",
      imageLoading: "正在加载图片",
      imageUnavailable: "图片不可用",
      sentYou: "给您发送了 {files}"
    },
    ru: {
      stillWorking: "Я всё ещё готовлю ответ. Спасибо за ожидание.",
      refuseUnsupportedType: "Этот тип файла не поддерживается. Отправьте фото (JPEG, PNG или WebP) или PDF.",
      refuseTooLarge: "Этот файл слишком большой. Ограничение — 10 МБ.",
      refuseTooManyPixels: "Это изображение слишком большое. Отправьте фото поменьше.",
      refuseAnimated: "Анимированные изображения не поддерживаются. Отправьте обычное фото.",
      refuseMalformedImage: "Не удалось прочитать это изображение. Попробуйте другое.",
      refuseMalformedPdf: "Не удалось прочитать этот PDF. Попробуйте другой.",
      refuseActivePdf: "Этот PDF нельзя принять: он содержит активное содержимое. Отправьте обычный PDF или фото.",
      refuseEncryptedPdf: "Этот PDF защищён паролем. Снимите пароль и повторите попытку.",
      refuseAttachmentsOff: "Фото и PDF отключены для этого чата. Пожалуйста, напишите сообщение текстом.",
      refuseQuota: "Сейчас мы не можем принять больше файлов. Попробуйте позже.",
      refuseMalware: "Этот файл нельзя принять.",
      refuseScanUnavailable: "Сейчас мы не можем принять файлы. Попробуйте позже.",
      refuseRateLimited: "Вы отправили много файлов. Подождите немного и повторите попытку.",
      queuedText: "Чат обновлён. Ваш файл сохранён и будет отправлен сразу после следующего сообщения.",
      pickedText: "Ваш файл будет отправлен сразу после сообщения.",
      uploading: "Загрузка {name}",
      removeFile: "Удалить {name}",
      cancelUpload: "Отменить загрузку {name}",
      openImage: "Открыть изображение {name}",
      download: "Скачать {name}",
      imageLoading: "Загрузка изображения",
      imageUnavailable: "Изображение недоступно",
      sentYou: "Отправил(а) вам {files}"
    }
  };
  for (var extraLocale in CHROME_EXTRA) {
    if (Object.prototype.hasOwnProperty.call(CHROME_EXTRA, extraLocale) && CATALOG[extraLocale]) {
      for (var extraKey in CHROME_EXTRA[extraLocale]) {
        if (Object.prototype.hasOwnProperty.call(CHROME_EXTRA[extraLocale], extraKey)) {
          CATALOG[extraLocale][extraKey] = CHROME_EXTRA[extraLocale][extraKey];
        }
      }
    }
  }

  function normalizeLocale(raw) {
    if (typeof raw !== "string") return "";
    var l = raw.trim().toLowerCase().replace(/_/g, "-");
    if (!l) return "";
    var base = l.split("-")[0];
    if (base === "zh") return "zh";
    if (base === "iw") return "he";
    return SUPPORTED[base] ? base : "";
  }

  var LOCALE = (function () {
    var candidates = [];
    try {
      if (document.documentElement) candidates.push(document.documentElement.getAttribute("lang"));
    } catch (e) {
      /* no document element */
    }
    try {
      candidates.push(script.getAttribute("data-lang"));
    } catch (e) {
      /* no script attribute */
    }
    try {
      if (typeof navigator !== "undefined" && navigator && navigator.language) {
        candidates.push(navigator.language);
      }
    } catch (e) {
      /* no navigator */
    }
    for (var i = 0; i < candidates.length; i++) {
      var n = normalizeLocale(candidates[i]);
      if (n) return n;
    }
    return "en";
  })();

  function t(key, vars) {
    var cat = CATALOG[LOCALE] || CATALOG.en;
    var s = cat[key];
    if (s == null) s = CATALOG.en[key];
    if (s == null) s = key;
    if (vars) {
      s = s.replace(/\{(\w+)\}/g, function (m, k) {
        return vars[k] != null ? String(vars[k]) : m;
      });
    }
    return s;
  }

  // ---- state ----------------------------------------------------------------------------------------------------
  function randomId() {
    var c = window.crypto;
    if (c && typeof c.randomUUID === "function") return c.randomUUID().replace(/-/g, "");
    var bytes = new Uint8Array(16);
    if (c && c.getRandomValues) {
      c.getRandomValues(bytes);
    } else {
      for (var i = 0; i < 16; i++) bytes[i] = Math.floor(Math.random() * 256);
    }
    var out = "";
    for (var j = 0; j < bytes.length; j++) out += (bytes[j] + 256).toString(16).slice(1);
    return out;
  }

  function load() {
    try {
      var raw = window.sessionStorage.getItem(STORE);
      if (raw) {
        var s = JSON.parse(raw);
        if (s && typeof s.visitor === "string" && /^[A-Za-z0-9_-]{8,64}$/.test(s.visitor) && Array.isArray(s.messages)) {
          var msgs = s.messages.filter(function (m) {
            return m && (m.role === "user" || m.role === "assistant") && typeof m.text === "string";
          });
          var conv = typeof s.conv === "string" && /^wc_[0-9a-f]{32}$/.test(s.conv) ? s.conv : null;
          var token = conv && typeof s.token === "string" ? s.token : null;
          var session = typeof s.session === "string" && s.session.length <= 256 ? s.session : null;
          var pending =
            s.pending && typeof s.pending.text === "string" && typeof s.pending.id === "string" ? s.pending : null;
          return {
            visitor: s.visitor,
            messages: msgs.slice(-KEEP),
            open: !!s.open,
            conv: conv,
            token: token,
            session: session,
            display: cleanDisplay(s.display),
            csat: s.csat !== false,
            attach: s.attach !== false,
            pending: pending,
            identified: s.identified === true,
            name: null,
            signIn: typeof s.signIn === "string" && s.signIn.length <= 2048 ? s.signIn : null,
            needSignIn: s.needSignIn === true,
            surfaces: {}
          };
        }
      }
    } catch (e) {
      /* storage blocked or corrupt: start fresh */
    }
    return {
      visitor: randomId(),
      messages: [],
      open: false,
      conv: null,
      token: null,
      session: null,
      display: {},
      csat: true,
      attach: true,
      pending: null,
      identified: false,
      name: null,
      signIn: null,
      needSignIn: false,
      surfaces: {}
    };
  }

  /* The customer's first name for the greeting: text only, <= 40 chars. */
  function cleanName(n) {
    if (typeof n !== "string") return null;
    var first = n.trim().split(/\s+/)[0] || "";
    return first ? first.slice(0, 40) : null;
  }

  /* The sign-in link: https (or http on localhost), a relative URL resolved against the HOST page (the sign-in is the
     host shop's, not the edge's); else null. */
  function signInHref(raw) {
    if (typeof raw !== "string" || !raw || raw.length > 2048) return null;
    try {
      var u = new URL(raw, window.location.href);
      if (u.protocol === "https:") return u.href;
      if (u.protocol === "http:" && (u.hostname === "localhost" || u.hostname === "127.0.0.1")) return u.href;
    } catch (e) {
      /* malformed */
    }
    return null;
  }

  /* Only known fields of the expected shape: title <= 60, greeting <= 280, colour #rrggbb, at most 4 questions
     of <= 80 chars each. */
  function cleanDisplay(d) {
    var out = {};
    if (!d || typeof d !== "object") return out;
    if (typeof d.title === "string" && d.title.trim()) out.title = d.title.trim().slice(0, 60);
    if (typeof d.greeting === "string" && d.greeting.trim()) out.greeting = d.greeting.trim().slice(0, 280);
    var c = typeof d.colour === "string" ? d.colour : d.color;
    if (typeof c === "string" && /^#[0-9a-fA-F]{6}$/.test(c)) out.colour = c;
    if (typeof d.disclosure === "string" && d.disclosure.trim()) out.disclosure = d.disclosure.trim().slice(0, 280);
    if (Array.isArray(d.suggestions)) {
      var s = [];
      for (var i = 0; i < d.suggestions.length && s.length < 4; i++) {
        var q = typeof d.suggestions[i] === "string" ? d.suggestions[i].trim() : "";
        if (q) s.push(q.slice(0, 80));
      }
      if (s.length) out.suggestions = s;
    }
    return out;
  }

  var state = load();

  function save() {
    state.messages = state.messages.slice(-KEEP);
    try {
      /* the customer's name is kept in memory only, never in sessionStorage */
      var stored = {};
      for (var k in state) {
        if (Object.prototype.hasOwnProperty.call(state, k) && k !== "name" && k !== "surfaces") stored[k] = state[k];
      }
      window.sessionStorage.setItem(STORE, JSON.stringify(stored));
    } catch (e) {
      /* storage unavailable: the conversation lives in memory only */
    }
  }

  // ---- DOM ------------------------------------------------------------------------------------------------------
  var CSS =
    ":host{all:initial}" +
    "*{box-sizing:border-box;font-family:system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}" +
    ".root{--bg:#fff;--fg:#1d2330;--muted:#5b6475;--line:#dfe3ea;--accent:#2f5bea;--accent-fg:#fff;--me:#2f5bea;--me-fg:#fff;--them:#eef1f6;--err:#b42318}" +
    "@media (prefers-color-scheme:dark){.root{--bg:#1a1e25;--fg:#e6e8ec;--muted:#9aa3b2;--line:#2c323c;--accent:#6b8cff;--accent-fg:#0d1020;--me:#6b8cff;--me-fg:#0d1020;--them:#262b34;--err:#ff8a80}}" +
    ".launcher{position:fixed;right:20px;bottom:20px;z-index:2147483646;width:56px;height:56px;border-radius:50%;border:0;cursor:pointer;background:var(--accent);color:var(--accent-fg);box-shadow:0 4px 16px rgba(0,0,0,.25);display:flex;align-items:center;justify-content:center}" +
    ".launcher:focus-visible,button:focus-visible,textarea:focus-visible{outline:3px solid var(--accent);outline-offset:2px}" +
    ".launcher svg{width:26px;height:26px;fill:currentColor}" +
    ".panel{position:fixed;right:20px;bottom:88px;z-index:2147483647;width:min(380px,calc(100vw - 32px));height:min(560px,calc(100vh - 120px));display:flex;flex-direction:column;background:var(--bg);color:var(--fg);border:1px solid var(--line);border-radius:14px;box-shadow:0 12px 40px rgba(0,0,0,.25);overflow:hidden}" +
    ".panel[hidden]{display:none}" +
    ".root[dir=\"rtl\"] .launcher{right:auto;left:20px}" +
    ".root[dir=\"rtl\"] .panel{right:auto;left:20px}" +
    "@media (max-width:480px){.panel{right:16px;left:16px;width:auto;bottom:84px}.root[dir=\"rtl\"] .panel{right:16px;left:16px}}" +
    ".head{display:flex;align-items:center;justify-content:space-between;padding:12px 14px;border-bottom:1px solid var(--line);font-weight:600;font-size:15px}" +
    ".close{border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:22px;line-height:1;padding:2px 6px;border-radius:6px}" +
    ".list{flex:1;overflow-y:auto;padding:14px;display:flex;flex-direction:column;gap:8px;font-size:14px;line-height:1.45}" +
    ".msg{max-width:85%;padding:8px 11px;border-radius:12px;white-space:pre-wrap;overflow-wrap:anywhere}" +
    ".md{white-space:normal}.md p,.md ul,.md ol,.md blockquote,.md pre,.md .table-wrap{margin:0}.md *+p,.md *+ul,.md *+ol,.md *+blockquote,.md *+pre,.md *+.table-wrap{margin-top:6px}.md ul,.md ol{padding-left:18px}.md li+li{margin-top:3px}" +
    ".md code{font-family:ui-monospace,monospace;font-size:.92em;padding:0 3px;border-radius:4px;background:rgba(127,127,127,.18)}.md a{color:inherit}" +
    ".md h1,.md h2,.md h3,.md h4{margin:10px 0 0;line-height:1.25;font-weight:650}.md h1{font-size:1.22em}.md h2{font-size:1.14em}.md h3{font-size:1.06em}.md h4{font-size:1em}" +
    ".md *+h1,.md *+h2,.md *+h3,.md *+h4{margin-top:10px}" +
    ".md pre{padding:8px 10px;border-radius:6px;background:rgba(127,127,127,.14);overflow-x:auto}.md pre code{padding:0;background:none;font-size:.9em;white-space:pre}" +
    ".md blockquote{padding:2px 0 2px 10px;border-left:3px solid rgba(127,127,127,.4);color:var(--muted)}.md blockquote p+p,.md blockquote *+p{margin-top:4px}" +
    ".md hr{border:0;border-top:1px solid var(--line);margin:10px 0}.md del{text-decoration:line-through}" +
    ".md .table-wrap{overflow-x:auto}.md table{border-collapse:collapse;font-size:.95em}.md th,.md td{border:1px solid var(--line);padding:4px 8px;text-align:left;vertical-align:top}.md th{background:rgba(127,127,127,.12);font-weight:600}.md th.al-center,.md td.al-center{text-align:center}.md th.al-right,.md td.al-right{text-align:right}" +
    ".root[dir=\"rtl\"] .md ul,.root[dir=\"rtl\"] .md ol{padding-left:0;padding-right:18px}" +
    ".root[dir=\"rtl\"] .md blockquote{padding:2px 10px 2px 0;border-left:0;border-right:3px solid rgba(127,127,127,.4)}" +
    ".root[dir=\"rtl\"] .md th,.root[dir=\"rtl\"] .md td{text-align:right}.root[dir=\"rtl\"] .md th.al-center,.root[dir=\"rtl\"] .md td.al-center{text-align:center}.root[dir=\"rtl\"] .md th.al-right,.root[dir=\"rtl\"] .md td.al-right{text-align:left}" +
    ".user{align-self:flex-end;background:var(--me);color:var(--me-fg);border-bottom-right-radius:4px}" +
    ".assistant{align-self:flex-start;background:var(--them);color:var(--fg);border-bottom-left-radius:4px}" +
    ".root[dir=\"rtl\"] .user{border-bottom-right-radius:12px;border-bottom-left-radius:4px}" +
    ".root[dir=\"rtl\"] .assistant{border-bottom-left-radius:12px;border-bottom-right-radius:4px}" +
    ".sources{align-self:flex-start;display:flex;flex-direction:column;gap:2px;max-width:85%;padding:6px 10px;font-size:12.5px;border-left:2px solid var(--line)}" +
    ".root[dir=\"rtl\"] .sources{border-left:0;border-right:2px solid var(--line)}" +
    ".sources-h{color:var(--muted);font-weight:600}" +
    ".sources a{color:var(--accent);text-decoration:none;overflow-wrap:anywhere}" +
    ".sources a:hover{text-decoration:underline}" +
    ".who{align-self:flex-start;margin:4px 0 -4px 4px;color:var(--muted);font-size:12px}" +
    ".root[dir=\"rtl\"] .who{margin-left:0;margin-right:4px}" +
    ".empty{color:var(--muted);font-size:13px;text-align:center;margin:auto 0}" +
    ".suggests{display:flex;flex-wrap:wrap;gap:6px;margin:2px 0}" +
    ".suggest{font:inherit;font-size:13px;padding:6px 10px;border-radius:999px;border:1px solid var(--line);background:var(--them);color:var(--fg);cursor:pointer;text-align:left}" +
    ".root[dir=\"rtl\"] .suggest{text-align:right}" +
    ".suggest:hover{border-color:var(--accent)}" +
    ".typing{align-self:flex-start;display:flex;gap:4px;padding:10px 12px;background:var(--them);border-radius:12px}" +
    ".typing[hidden],.waiting[hidden]{display:none}" +
    ".waiting{align-self:flex-start;color:var(--muted);font-size:12px}" +
    ".typing span{width:6px;height:6px;border-radius:50%;background:var(--muted);animation:b 1.2s infinite ease-in-out}" +
    ".typing span:nth-child(2){animation-delay:.15s}.typing span:nth-child(3){animation-delay:.3s}" +
    "@keyframes b{0%,80%,100%{opacity:.3;transform:translateY(0)}40%{opacity:1;transform:translateY(-3px)}}" +
    "@media (prefers-reduced-motion:reduce){.typing span{animation:none}}" +
    ".status{min-height:0;padding:0 14px;font-size:12.5px;color:var(--err)}" +
    ".status:not(:empty){padding:6px 14px}" +
    ".status .retry{margin-inline-start:8px;border:0;background:transparent;color:var(--accent);font:inherit;font-weight:600;cursor:pointer;padding:0;text-decoration:underline}" +
    ".notice{align-self:stretch;display:flex;flex-wrap:wrap;align-items:baseline;gap:4px;padding:8px 11px;border:1px solid var(--line);border-inline-start:3px solid var(--accent);border-radius:10px;background:var(--them);color:var(--fg);font-size:13px}" +
    ".notice-prefix{font-weight:600}" +
    ".notice-body{white-space:pre-wrap;overflow-wrap:anywhere}" +
    ".notice-eta{color:var(--muted);font-size:12px}" +
    ".ts{display:flex;justify-content:center;font-size:12.5px;color:var(--muted)}.ts:not(:empty){padding:6px 14px}" +
    ".form{display:flex;gap:8px;padding:10px;border-top:1px solid var(--line)}" +
    "textarea{flex:1;resize:none;min-height:40px;max-height:120px;padding:9px 10px;border:1px solid var(--line);border-radius:10px;background:var(--bg);color:var(--fg);font-size:14px;line-height:1.4}" +
    ".send{border:0;border-radius:10px;padding:0 14px;background:var(--accent);color:var(--accent-fg);font-weight:600;font-size:14px;cursor:pointer}" +
    ".send:disabled{opacity:.5;cursor:default}" +
    ".csat{align-self:flex-start;display:flex;gap:6px}" +
    ".csat button{min-width:34px;height:34px;border:1px solid var(--line);border-radius:8px;background:var(--bg);color:var(--fg);cursor:pointer;font-size:14px}" +
    ".csat button:focus-visible{outline:3px solid var(--accent);outline-offset:2px}" +
    ".signin{display:flex;align-items:center;gap:10px;flex-wrap:wrap;padding:8px 14px;border-top:1px solid var(--line);font-size:13px;color:var(--fg)}" +
    ".signin[hidden]{display:none}" +
    ".signin a{display:inline-block;padding:6px 12px;border-radius:8px;background:var(--accent);color:var(--accent-fg);font-weight:600;text-decoration:none}" +
    ".attach{flex:none;width:40px;border:1px solid var(--line);border-radius:10px;background:var(--bg);color:var(--muted);cursor:pointer;display:flex;align-items:center;justify-content:center}" +
    ".attach[hidden]{display:none}" +
    ".attach:disabled{opacity:.45;cursor:default}.attach svg{width:20px;height:20px;fill:none;stroke:currentColor;stroke-width:2;stroke-linecap:round;stroke-linejoin:round}" +
    ".chips{list-style:none;margin:0;padding:6px 10px 0;display:flex;flex-wrap:wrap;gap:6px;border-top:1px solid var(--line)}.chips[hidden]{display:none}" +
    ".chip{display:flex;align-items:center;gap:6px;max-width:100%;padding:4px 6px 4px 10px;border:1px solid var(--line);border-radius:999px;font-size:12.5px;background:var(--them)}" +
    ".root[dir=\"rtl\"] .chip{padding:4px 10px 4px 6px}" +
    ".chip .name{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;max-width:140px}.chip progress{width:48px;height:6px}" +
    ".chip button{border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:16px;line-height:1;padding:2px 6px;border-radius:6px}" +
    ".files{display:flex;flex-wrap:wrap;gap:6px;margin-top:6px}" +
    ".thumb{padding:0;border:1px solid var(--line);border-radius:8px;background:var(--bg);cursor:pointer;overflow:hidden;line-height:0}.thumb img{display:block;max-width:160px;max-height:160px;object-fit:cover}" +
    ".thumb.wait{min-width:96px;min-height:64px;line-height:1.2;font-size:12px;color:var(--muted);padding:8px}" +
    ".filechip{display:inline-flex;align-items:center;gap:6px;border:1px solid var(--line);border-radius:8px;background:var(--bg);color:var(--fg);padding:6px 10px;font-size:13px;cursor:pointer}" +
    ".disclosure{padding:8px 14px;border-bottom:1px solid var(--line);font-size:12px;color:var(--muted)}" +
    ".disclosure[hidden]{display:none}" +
    ".surface{max-width:92%;align-self:flex-start}" +
    ".a2ui-card{border:1px solid var(--line);border-radius:12px;padding:12px;background:var(--bg);display:flex;flex-direction:column;gap:8px;box-shadow:0 1px 3px rgba(0,0,0,.06)}" +
    ".a2ui-col{display:flex;flex-direction:column;gap:6px}" +
    ".a2ui-row{display:flex;flex-direction:row;flex-wrap:wrap;gap:8px;align-items:center}" +
    ".a2ui-text{white-space:pre-wrap;overflow-wrap:anywhere}" +
    ".a2ui-caption{font-size:12px;color:var(--muted)}" +
    ".a2ui-btn{font:inherit;font-weight:600;font-size:14px;padding:8px 12px;border-radius:8px;border:1px solid var(--line);background:var(--them);color:var(--fg);cursor:pointer}" +
    ".a2ui-btn.a2ui-primary{background:var(--accent);color:var(--accent-fg);border-color:transparent}" +
    ".a2ui-btn.a2ui-borderless{background:transparent;border-color:transparent;color:var(--accent)}" +
    ".a2ui-btn:disabled{opacity:.5;cursor:default}" +
    ".a2ui-btn .a2ui-text{font-weight:inherit}" +
    ".a2ui-img{max-width:100%;border-radius:8px;display:block}" +
    ".a2ui-icon{font-size:16px;line-height:1}" +
    ".a2ui-divider{border-top:1px solid var(--line);margin:4px 0}" +
    ".a2ui-divider-v{border-top:0;border-left:1px solid var(--line);align-self:stretch;min-height:1em}" +
    ".a2ui-field{display:flex;flex-direction:column;gap:4px;font-size:13px}" +
    ".a2ui-label{font-size:12.5px;color:var(--muted);font-weight:600}" +
    ".a2ui-input{width:100%;padding:8px 10px;border:1px solid var(--line);border-radius:8px;background:var(--bg);color:var(--fg);font:inherit;font-size:14px}" +
    ".a2ui-check{display:flex;align-items:center;gap:6px;font-size:13.5px}" +
    ".a2ui-choice{display:flex;flex-direction:column;gap:4px}" +
    ".a2ui-slider{width:100%}" +
    ".a2ui-tabs{display:flex;flex-direction:column;gap:6px}" +
    ".a2ui-tabbar{display:flex;gap:6px;flex-wrap:wrap}" +
    ".a2ui-tab{font:inherit;font-size:13px;padding:5px 9px;border-radius:8px;border:1px solid var(--line);background:transparent;color:var(--fg);cursor:pointer}" +
    ".a2ui-tab[aria-selected=\"true\"]{background:var(--accent);color:var(--accent-fg);border-color:transparent}" +
    ".a2ui-tabbody{display:flex;flex-direction:column;gap:6px}"

  function el(tag, cls, attrs) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (attrs) {
      for (var k in attrs) {
        if (Object.prototype.hasOwnProperty.call(attrs, k)) n.setAttribute(k, attrs[k]);
      }
    }
    return n;
  }

  var host = el("div", null, { "data-nonagentic-webchat": key });
  var shadow = host.attachShadow ? host.attachShadow({ mode: "open" }) : host;
  /* CSP-safe styling: a constructable stylesheet lives in CSSOM (not gated by style-src), so a strict
     host page (style-src 'self') still renders the widget. Fall back to a <style> element only where
     adoptedStyleSheets is unavailable (or replaceSync throws). */
  var style = null;
  var adopted = false;
  try {
    if (typeof CSSStyleSheet === "function" && shadow && "adoptedStyleSheets" in shadow) {
      var sheet = new CSSStyleSheet();
      sheet.replaceSync(CSS);
      shadow.adoptedStyleSheets = [sheet];
      adopted = true;
    }
  } catch (e) {
    adopted = false;
  }
  if (!adopted) {
    style = document.createElement("style");
    style.textContent = CSS;
  }
  var root = el("div", "root");

  var panelId = "nwc-panel";
  var launcher = el("button", "launcher", {
    type: "button",
    "aria-label": t("openChat"),
    "aria-expanded": "false",
    "aria-controls": panelId
  });
  var svgNs = "http://www.w3.org/2000/svg";
  var icon = document.createElementNS(svgNs, "svg");
  icon.setAttribute("viewBox", "0 0 24 24");
  icon.setAttribute("aria-hidden", "true");
  var path = document.createElementNS(svgNs, "path");
  path.setAttribute("d", "M4 4h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H9l-5 4v-4H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2z");
  icon.appendChild(path);
  launcher.appendChild(icon);

  var panel = el("div", "panel", { id: panelId, role: "dialog", "aria-label": t("chatWithUs"), "aria-modal": "false" });
  panel.hidden = true;
  var head = el("div", "head");
  var title = el("span");
  title.textContent = t("chatWithUs");
  var closeBtn = el("button", "close", { type: "button", "aria-label": t("closeChat") });
  closeBtn.textContent = "×";
  head.appendChild(title);
  head.appendChild(closeBtn);
  var disclosure = el("div", "disclosure");
  disclosure.hidden = true;
  var SURF = typeof globalThis !== "undefined" ? globalThis.NonAgenticWebchatSurface : null;

  /* The list is rebuilt on every render, so it is not live itself; `live` announces each new message once. */
  var list = el("div", "list", { role: "log", "aria-live": "off", "aria-label": t("messages"), tabindex: "0" });
  var live = el("div", "sr", { "aria-live": "polite", "aria-atomic": "true", "data-live": "" });
  /* Visually hidden even when the host page blocks the shadow <style> (CSSOM is not subject to style-src). */
  live.style.cssText =
    "position:absolute;width:1px;height:1px;margin:-1px;padding:0;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0";
  var typing = el("div", "typing", { role: "status", "aria-label": t("typing") });
  typing.appendChild(el("span"));
  typing.appendChild(el("span"));
  typing.appendChild(el("span"));
  typing.hidden = true;
  /* The line a slow answer gets next to the dots. It is said once through `live` (the list itself is not live). */
  var waiting = el("div", "waiting", { "data-waiting": "" });
  waiting.hidden = true;

  /* B7: the sign-in prompt, shown by a refused assertion or the agent's `sign_in` event. */
  var signBox = el("div", "signin");
  signBox.hidden = true;
  var signText = el("span");
  var signLink = el("a", null, { rel: "noopener" });
  signLink.textContent = t("signIn");
  signLink.hidden = true;
  signBox.appendChild(signText);
  signBox.appendChild(signLink);

  var status = el("div", "status", { role: "alert" });
  /* B14: the Turnstile challenge, when the binding asks for one. */
  var tsBox = el("div", "ts");
  var form = el("form", "form");
  var input = el("textarea", null, {
    rows: "1",
    "aria-label": t("message"),
    placeholder: t("placeholder"),
    maxlength: String(MAX_CHARS)
  });
  var sendBtn = el("button", "send", { type: "submit", "aria-label": t("sendMessage") });
  sendBtn.textContent = t("send");
  var attachBtn = el("button", "attach", { type: "button", "aria-label": t("attach") });
  var clip = document.createElementNS(svgNs, "svg");
  clip.setAttribute("viewBox", "0 0 24 24");
  clip.setAttribute("aria-hidden", "true");
  var clipPath = document.createElementNS(svgNs, "path");
  clipPath.setAttribute(
    "d",
    "M21 11.5l-8.6 8.6a5.5 5.5 0 0 1-7.8-7.8l8.6-8.6a3.7 3.7 0 0 1 5.2 5.2l-8.6 8.6a1.8 1.8 0 0 1-2.6-2.6l7.9-7.9"
  );
  clip.appendChild(clipPath);
  attachBtn.appendChild(clip);
  var fileInput = el("input", null, { type: "file", accept: ACCEPT, multiple: "", tabindex: "-1", "aria-hidden": "true" });
  fileInput.hidden = true;
  var chipsBox = el("ul", "chips", { "aria-label": t("filesToSend") });
  chipsBox.hidden = true;
  form.appendChild(attachBtn);
  form.appendChild(fileInput);
  form.appendChild(input);
  form.appendChild(sendBtn);

  panel.appendChild(head);
  panel.appendChild(disclosure);
  panel.appendChild(list);
  panel.appendChild(signBox);
  panel.appendChild(tsBox);
  panel.appendChild(status);
  panel.appendChild(chipsBox);
  panel.appendChild(form);
  panel.appendChild(live);
  root.appendChild(launcher);
  root.appendChild(panel);
  if (style) shadow.appendChild(style);
  shadow.appendChild(root);

  // ---- rendering ------------------------------------------------------------------------------------------------
  /* Markdown subset -> DOM. The parser/renderer lives in webchat_markdown.js (served concatenated before this
     file by the edge): every piece of message text goes in through createTextNode / textContent, a scheme link is
     https only, and a bare host is linked through https; raw HTML stays text. */
  var MD = typeof globalThis !== "undefined" ? globalThis.NonAgenticWebchatMarkdown : null;
  function markdown(box, text) {
    if (MD && typeof MD.renderMarkdown === "function") MD.renderMarkdown(document, box, text);
    else box.textContent = String(text == null ? "" : text);
  }

  function bubble(role, text) {
    var b = el("div", "msg " + (role === "user" ? "user" : "assistant md"));
    if (role === "user") b.textContent = text;
    else markdown(b, text);
    return b;
  }

  /* The answer's sources: a labelled list of links after the answer. Built with textContent and a fixed
     target/rel; nothing here is inserted as HTML. */
  function sourcesBox(citations) {
    var box = el("div", "sources", { "aria-label": t("sources") });
    var head = el("div", "sources-h");
    head.textContent = t("sources");
    box.appendChild(head);
    for (var i = 0; i < citations.length; i++) {
      var c = citations[i];
      var item = c.url
        ? el("a", "source", { href: c.url, target: "_blank", rel: "noopener noreferrer" })
        : el("span", "source");
      item.textContent = c.title;
      box.appendChild(item);
    }
    return box;
  }

  /* The CSAT answer: five buttons that send the digit as a message. */
  function csatButtons() {
    var row = el("div", "csat", { role: "group", "aria-label": t("rateConversation") });
    for (var n = 1; n <= 5; n++) {
      (function (digit) {
        var b = el("button", null, { type: "button", "aria-label": t("rateOf", { n: digit }), "data-csat": digit });
        b.textContent = digit;
        b.addEventListener("click", function () {
          if (busy) return;
          send(digit);
        });
        row.appendChild(b);
      })(String(n));
    }
    return row;
  }


  // ---- attachments (SW-9) ----------------------------------------------------------------------------------------
  /* Refs from the wire or the stored turns: only well-formed ones, only types the server stores. */
  function cleanRefs(raw) {
    var out = [];
    if (!Array.isArray(raw)) return out;
    for (var i = 0; i < raw.length && out.length < 5; i++) {
      var r = raw[i];
      if (!r || typeof r !== "object") continue;
      if (typeof r.id !== "string" || !/^[0-9a-f-]{36}$/.test(r.id)) continue;
      if (typeof r.media_type !== "string" || !SHOWN_TYPES[r.media_type]) continue;
      out.push({
        id: r.id,
        media_type: r.media_type,
        display_name: typeof r.display_name === "string" && r.display_name ? r.display_name.slice(0, 80) : "file",
        byte_size: typeof r.byte_size === "number" ? r.byte_size : 0
      });
    }
    return out;
  }

  /* Bytes are fetched with the session as a Bearer and shown from a blob: URL, so no token is ever in a src/href. */
  var blobs = {};
  function fetchBlob(ref) {
    if (blobs[ref.id]) return blobs[ref.id];
    if (!state.conv || !state.token || !state.session) return Promise.resolve(null);
    var p = fetch(convUrl("attachments/" + ref.id), { mode: "cors", credentials: "omit", headers: convHeaders() })
      .then(function (res) {
        return res.ok ? res.blob() : null;
      })
      .then(function (blob) {
        if (!blob) {
          delete blobs[ref.id];
          return null;
        }
        return URL.createObjectURL(blob);
      })
      .catch(function () {
        delete blobs[ref.id];
        return null;
      });
    blobs[ref.id] = p;
    return p;
  }
  function dropBlobs() {
    var old = blobs;
    blobs = {};
    Object.keys(old).forEach(function (k) {
      old[k].then(function (u) {
        if (u) URL.revokeObjectURL(u);
      });
    });
  }

  function filesBox(refs, role) {
    var box = el("div", "files");
    refs.forEach(function (ref) {
      if (ref.media_type === "application/pdf") {
        var chip = el("button", "filechip", {
          type: "button",
          "aria-label": t("download", { name: ref.display_name })
        });
        chip.textContent = "PDF " + ref.display_name;
        chip.addEventListener("click", function () {
          fetchBlob(ref).then(function (u) {
            if (!u) return setStatus(t("fileOpenFailed"));
            var a = el("a", null, { href: u, download: ref.display_name });
            shadow.appendChild(a);
            a.click();
            shadow.removeChild(a);
          });
        });
        box.appendChild(chip);
        return;
      }
      var thumb = el("button", "thumb wait", {
        type: "button",
        "aria-label": t("openImage", { name: ref.display_name })
      });
      thumb.textContent = t("imageLoading");
      var url = null;
      fetchBlob(ref).then(function (u) {
        if (!u) {
          thumb.textContent = t("imageUnavailable");
          return;
        }
        url = u;
        var img = el("img", null, { alt: ref.display_name });
        img.src = u;
        thumb.className = "thumb";
        thumb.textContent = "";
        thumb.appendChild(img);
      });
      thumb.addEventListener("click", function () {
        if (url) window.open(url, "_blank", "noopener");
      });
      box.appendChild(thumb);
    });
    return box;
  }

  /* The files waiting for the next message (memory only): {name, status: preparing|uploading|ready, progress, ref}. */
  var chips = [];
  function renderChips() {
    while (chipsBox.firstChild) chipsBox.removeChild(chipsBox.firstChild);
    chips.forEach(function (c) {
      var li = el("li", "chip");
      var name = el("span", "name");
      name.textContent = c.name;
      li.appendChild(name);
      if (c.status !== "ready" && c.status !== "queued") {
        var pr = el("progress", null, { max: "100", "aria-label": t("uploading", { name: c.name }) });
        if (c.status === "uploading") pr.value = c.progress;
        li.appendChild(pr);
      }
      var x = el("button", null, {
        type: "button",
        "aria-label": t(c.status === "ready" ? "removeFile" : "cancelUpload", { name: c.name })
      });
      x.textContent = "×";
      x.addEventListener("click", function () {
        c.cancelled = true;
        if (c.xhr) c.xhr.abort();
        chips = chips.filter(function (o) {
          return o !== c;
        });
        renderChips();
      });
      li.appendChild(x);
      chipsBox.appendChild(li);
    });
    chipsBox.hidden = chips.length === 0;
    attachBtn.hidden = state.attach === false;
    /* enabled as soon as a session exists; a file picked before the conversation does is queued (addFiles) */
    attachBtn.disabled = !state.session;
    attachBtn.title = attachBtn.disabled ? t("attachSoon") : "";
  }

  function refusalText(status, body) {
    var e = body && body.error;
    var key = e && (e.reason || e.code);
    if (key && REFUSALS[key]) return REFUSALS[key];
    if (status === 429) return REFUSALS.rate_limited;
    if (status === 413) return REFUSALS.too_large;
    if (status === 401 || status === 403) return t("sessionEnded");
    if (status === 0 || status === 503) return t("errUnreachable");
    return t("fileSendFailed");
  }

  function typeOk(f) {
    if (f.type) return ACCEPT.indexOf(f.type.toLowerCase()) >= 0;
    return /\.(jpe?g|png|webp|pdf|heic|heif)$/i.test(f.name || "");
  }

  /* HEIC and big photos become a JPEG of at most 4096 px when this browser can decode them; else the file as is. */
  async function prepare(file) {
    var t = (file.type || "").toLowerCase();
    var heic = t === "image/heic" || t === "image/heif" || /\.(heic|heif)$/i.test(file.name || "");
    if (t === "application/pdf" || (!heic && (t.indexOf("image/") !== 0 || file.size <= CONVERT_ABOVE))) return file;
    try {
      var bmp = null;
      if (typeof window.createImageBitmap === "function") bmp = await window.createImageBitmap(file);
      if (!bmp) return file;
      var scale = Math.min(1, MAX_SIDE / Math.max(bmp.width, bmp.height));
      var canvas = document.createElement("canvas");
      canvas.width = Math.max(1, Math.round(bmp.width * scale));
      canvas.height = Math.max(1, Math.round(bmp.height * scale));
      var ctx = canvas.getContext("2d");
      if (!ctx) return file;
      ctx.drawImage(bmp, 0, 0, canvas.width, canvas.height);
      if (typeof bmp.close === "function") bmp.close();
      var blob = await new Promise(function (resolve) {
        canvas.toBlob(resolve, "image/jpeg", JPEG_QUALITY);
      });
      if (!blob || (!heic && blob.size >= file.size)) return file;
      var base_ = (file.name || "photo").replace(/\.[^.]*$/, "") || "photo";
      return new File([blob], base_ + ".jpg", { type: "image/jpeg" });
    } catch (e) {
      return file;
    }
  }

  function uploadFile(chip, file) {
    return new Promise(function (resolve) {
      var xhr = new XMLHttpRequest();
      chip.xhr = xhr;
      var fd = new FormData();
      fd.append("conversation", state.conv);
      fd.append("token", state.token);
      fd.append("file", file, file.name || "file");
      xhr.open("POST", ATTACH_URL);
      xhr.setRequestHeader("authorization", "Bearer " + state.session);
      if (xhr.upload) {
        xhr.upload.onprogress = function (e) {
          if (e.lengthComputable) {
            chip.progress = Math.round((e.loaded * 100) / e.total);
            renderChips();
          }
        };
      }
      xhr.onload = function () {
        var body = null;
        try {
          body = JSON.parse(xhr.responseText);
        } catch (e) {
          body = null;
        }
        resolve({ status: xhr.status, body: body });
      };
      xhr.onerror = function () {
        resolve({ status: 0, body: null });
      };
      xhr.onabort = function () {
        resolve({ aborted: true });
      };
      xhr.send(fd);
    });
  }


  /* The admin turned customer files off (422 attachments_off, or the history read says so): hide the paperclip now,
     remember it for this tab's stored session, drop every waiting file and say why in plain words. */
  function filesTurnedOff(quiet) {
    state.attach = false;
    chips.forEach(function (c) {
      c.cancelled = true;
      if (c.xhr) c.xhr.abort();
    });
    chips = [];
    save();
    renderChips();
    if (!quiet) setStatus(REFUSALS.attachments_off);
  }

  /* A 401 is the session itself (ended, or its channel moved env on publish): drop it and its conversation; the next
     message opens both again. */
  function dropSession() {
    epoch += 1;
    opening = null;
    state.session = null;
    state.conv = null;
    state.token = null;
    closeEvents();
    save();
  }

  /* Prepare and upload one chip. Resolves "ok", "queued" (401: the file waits for a new conversation), or "gone". */
  async function uploadOne(chip, f) {
    chip.status = "preparing";
    renderChips();
    var prepared = await prepare(f);
    if (chip.cancelled) return "gone";
    if (prepared.size > MAX_FILE_BYTES) {
      chips = chips.filter(function (o) {
        return o !== chip;
      });
      renderChips();
      setStatus(REFUSALS.too_large);
      return "gone";
    }
    chip.name = (prepared.name || chip.name).slice(0, 80);
    chip.file = prepared;
    chip.status = "uploading";
    renderChips();
    var r = await uploadFile(chip, prepared);
    chip.xhr = null;
    if (r.aborted || chip.cancelled) return "gone";
    if (r.status === 401) {
      dropSession();
      chip.status = "queued";
      chip.progress = 0;
      renderChips();
      setStatus(t("queuedText"));
      return "queued";
    }
    if (r.status === 422 && r.body && r.body.error && r.body.error.reason === "attachments_off") {
      filesTurnedOff();
      return "gone";
    }
    var refs = r.status === 201 ? cleanRefs([r.body]) : [];
    if (!refs.length) {
      chips = chips.filter(function (o) {
        return o !== chip;
      });
      renderChips();
      setStatus(refusalText(r.status, r.body));
      return "gone";
    }
    chip.ref = refs[0];
    chip.status = "ready";
    renderChips();
    live.textContent = t("attached", { name: chip.ref.display_name });
    return "ok";
  }

  async function addFiles(fileList) {
    setStatus("");
    if (state.attach === false) return;
    var files = Array.prototype.slice.call(fileList || []);
    /* no conversation yet: every file waits as a queued chip and uploads after the first message (drainQueued) */
    var early = !state.conv || !state.token || !state.session;
    var held = early;
    for (var i = 0; i < files.length; i++) {
      var f = files[i];
      if (state.attach === false) return;
      if (chips.length >= MAX_FILES) {
        setStatus(t("maxFiles", { n: MAX_FILES }));
        return;
      }
      if (!typeOk(f)) {
        setStatus(REFUSALS.unsupported_type);
        continue;
      }
      var chip = { name: (f.name || "file").slice(0, 80), status: "preparing", progress: 0, ref: null, xhr: null, cancelled: false, file: f };
      chips.push(chip);
      if (held) {
        /* the session ended under an earlier file of this batch: the rest wait for a new conversation too */
        chip.status = "queued";
        renderChips();
        continue;
      }
      if ((await uploadOne(chip, f)) === "queued") held = true;
    }
    if (early && chips.some(function (c) { return c.status === "queued"; })) setStatus(t("pickedText"));
  }

  /* After a message opened a new conversation: upload the files that were waiting for one (once; a second 401 re-queues). */
  async function drainQueued() {
    if (!state.conv || !state.token || !state.session) return;
    var waiting = chips.filter(function (c) {
      return c.status === "queued";
    });
    for (var i = 0; i < waiting.length; i++) {
      if (waiting[i].cancelled) continue;
      if (state.attach === false) return;
      if ((await uploadOne(waiting[i], waiting[i].file)) === "queued") return;
    }
    if (waiting.length && !chips.some(function (c) { return c.status === "queued"; })) setStatus("");
    /* the files the customer picked first follow the message they were picked with, as a message of their own */
    var uploaded = waiting.filter(function (c) {
      return c.status === "ready" && !c.cancelled;
    });
    if (uploaded.length && !busy) send("", { files: true });
  }

  function scrollDown() {
    list.scrollTop = list.scrollHeight;
  }

  /* #rrggbb → the readable foreground on it (WCAG relative luminance). */
  function onColour(hex) {
    var lum = 0;
    var w = [0.2126, 0.7152, 0.0722];
    for (var i = 0; i < 3; i++) {
      var c = parseInt(hex.slice(1 + 2 * i, 3 + 2 * i), 16) / 255;
      lum += w[i] * (c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4));
    }
    return lum > 0.4 ? "#0d1020" : "#ffffff";
  }

  function applyLocale() {
    var rtl = !!RTL[LOCALE];
    root.setAttribute("dir", rtl ? "rtl" : "ltr");
    root.setAttribute("lang", LOCALE);
    panel.setAttribute("lang", LOCALE);
    launcher.setAttribute("aria-label", panel.hidden ? t("openChat") : t("closeChat"));
    closeBtn.setAttribute("aria-label", t("closeChat"));
    list.setAttribute("aria-label", t("messages"));
    typing.setAttribute("aria-label", t("typing"));
    signLink.textContent = t("signIn");
    input.setAttribute("aria-label", t("message"));
    input.setAttribute("placeholder", t("placeholder"));
    sendBtn.setAttribute("aria-label", t("sendMessage"));
    sendBtn.textContent = t("send");
    attachBtn.setAttribute("aria-label", t("attach"));
    chipsBox.setAttribute("aria-label", t("filesToSend"));
  }

  function applyDisplay() {
    var d = state.display || {};
    applyLocale();
    title.textContent = d.title || t("chatWithUs");
    panel.setAttribute("aria-label", d.title || t("chatWithUs"));
    var disc = typeof d.disclosure === "string" && d.disclosure.trim() ? d.disclosure.trim() : t("disclosure");
    disclosure.textContent = disc;
    disclosure.hidden = !disc;
    if (d.colour) {
      var fg = onColour(d.colour);
      root.style.setProperty("--accent", d.colour);
      root.style.setProperty("--me", d.colour);
      root.style.setProperty("--accent-fg", fg);
      root.style.setProperty("--me-fg", fg);
    }
  }

  function applySignIn() {
    var href = state.needSignIn ? signInHref(state.signIn) : null;
    /* A signed-in customer is never asked to sign in: a stored or raced needSignIn must not outlive identification. */
    signBox.hidden = !state.needSignIn || state.identified;
    signText.textContent = state.needSignIn ? t("signInText") : "";
    signLink.hidden = !href;
    if (href) signLink.setAttribute("href", href);
    else signLink.removeAttribute("href");
  }

  /* A handover notice is shown as a distinct row (not a normal assistant bubble), with its optional ETA. */
  function noticeRow(m) {
    var n = el("div", "notice handover-notice", { "data-kind": "handover_notice", role: "status" });
    var prefix = el("span", "notice-prefix");
    prefix.textContent = t("handover");
    n.appendChild(prefix);
    var body = el("span", "notice-body");
    body.textContent = m.text || "";
    n.appendChild(body);
    if (typeof m.eta_minutes === "number" && isFinite(m.eta_minutes) && m.eta_minutes > 0) {
      var eta = el("span", "notice-eta");
      eta.textContent = t("handoverEta", { minutes: m.eta_minutes });
      n.appendChild(eta);
    }
    return n;
  }

  function render() {
    while (list.firstChild) list.removeChild(list.firstChild);
    var greeting = state.display && state.display.greeting;
    if (state.identified && state.name) list.appendChild(bubble("assistant", t("welcomeBack", { name: state.name })));
    if (greeting) {
      list.appendChild(bubble("assistant", greeting));
    } else if (!state.messages.length && !(state.identified && state.name)) {
      var hint = el("div", "empty");
      hint.textContent = t("empty");
      list.appendChild(hint);
    }
    var suggests = state.display && state.display.suggestions;
    if (suggests && suggests.length && !state.messages.length) {
      var sbox = el("div", "suggests", { "aria-label": t("suggested") });
      for (var k = 0; k < suggests.length; k++) {
        (function (q) {
          var chip = el("button", "suggest", { type: "button" });
          chip.textContent = q;
          chip.addEventListener("click", function () {
            send(q);
          });
          sbox.appendChild(chip);
        })(suggests[k]);
      }
      list.appendChild(sbox);
    }
    for (var i = 0; i < state.messages.length; i++) {
      var m = state.messages[i];
      if (m.kind === "handover_notice") {
        list.appendChild(noticeRow(m));
        continue;
      }
      /* A staff reply names its author (B13 display name; textContent only). */
      if (m.role === "assistant" && typeof m.name === "string" && m.name) {
        var who = el("div", "who");
        who.textContent = m.name;
        list.appendChild(who);
      }
      var refs = cleanRefs(m.attachments);
      var b = m.text || !refs.length ? bubble(m.role, m.text) : el("div", "msg " + (m.role === "user" ? "user" : "assistant"));
      list.appendChild(b);
      if (refs.length) b.appendChild(filesBox(refs, m.role));
      if (m.role === "assistant" && m.citations && m.citations.length) list.appendChild(sourcesBox(m.citations));
    }
    if (SURF && state.surfaces) {
      for (var sid in state.surfaces) {
        if (Object.prototype.hasOwnProperty.call(state.surfaces, sid)) {
          var sbox = el("div", "surface");
          sbox.setAttribute("data-surface-id", sid);
          list.appendChild(sbox);
          try {
            SURF.render(document, sbox, sid, state.surfaces[sid], {
              onAction: handleSurfaceAction
            });
          } catch (e) {
            /* a malformed surface never breaks the chat */
          }
        }
      }
    }
    var last = state.messages[state.messages.length - 1];
    if (last && last.csat && state.csat) list.appendChild(csatButtons());
    list.appendChild(typing);
    list.appendChild(waiting);
    applySignIn();
    renderChips();
    scrollDown();
  }

  /* The sources a reply cites: a title (<= 300) plus, only when it is an http(s) one, its URL. A tenant document
     with no published page keeps its title and is shown unlinked. */
  function cleanCitations(list) {
    if (!Array.isArray(list)) return [];
    var out = [];
    for (var i = 0; i < list.length && out.length < 20; i++) {
      var c = list[i];
      if (!c || typeof c !== "object") continue;
      var url = c.provenance && typeof c.provenance.source_url === "string" ? c.provenance.source_url : "";
      var ok = /^https?:\/\//i.test(url);
      var title = typeof c.title === "string" && c.title ? c.title.slice(0, 300) : "";
      if (!title && ok) title = url;
      if (!title) continue;
      out.push({ title: title, url: ok ? url : "" });
    }
    return out;
  }

  /* A new message from the other side: stored, rendered, announced once. `citations` (the answer's sources) is
     kept on the message so its "Sources" list survives a re-render; it is only ever set with textContent.
     Dedupe is id/echo-aware: a repeated delivery with the same stable message id (the POST answer and its SSE
     echo, a replayed event) updates the existing message in place, while a distinct message with the same text
     is appended again — repeated answers are genuine content. A message without an id is never text-deduped. */
  function receive(text, kind, name, files, citations, opts) {
    opts = opts || {};
    kind = typeof kind === "string" && kind ? kind : kind ? "csat_request" : "text";
    var id = typeof opts.id === "string" && opts.id ? opts.id : null;
    var eta =
      typeof opts.etaMinutes === "number" && isFinite(opts.etaMinutes) && opts.etaMinutes > 0
        ? opts.etaMinutes
        : null;
    var cleaned = cleanCitations(citations);
    if (id) {
      var existing = null;
      for (var j = state.messages.length - 1; j >= 0; j--) {
        if (state.messages[j] && state.messages[j].id === id) {
          existing = state.messages[j];
          break;
        }
      }
      if (existing) {
        var changed = false;
        if (kind === "csat_request" && !existing.csat) {
          existing.csat = true;
          changed = true;
        }
        if (kind === "handover_notice" && existing.kind !== "handover_notice") {
          existing.kind = "handover_notice";
          changed = true;
        }
        if (eta && existing.eta_minutes !== eta) {
          existing.eta_minutes = eta;
          changed = true;
        }
        if (cleaned.length && !(existing.citations && existing.citations.length)) {
          existing.citations = cleaned;
          changed = true;
        }
        if (typeof name === "string" && name && !existing.name) {
          existing.name = name.slice(0, 80);
          changed = true;
        }
        if (files && files.length && !(existing.attachments && existing.attachments.length)) {
          existing.attachments = files;
          changed = true;
        }
        if (changed) {
          save();
          render();
        }
        return;
      }
    }
    var m = { role: "assistant", text: text };
    if (id) m.id = id;
    if (kind === "csat_request") m.csat = true;
    else if (kind === "handover_notice") m.kind = "handover_notice";
    if (eta) m.eta_minutes = eta;
    if (cleaned.length) m.citations = cleaned;
    if (typeof name === "string" && name) m.name = name.slice(0, 80);
    if (files && files.length) m.attachments = files;
    state.messages.push(m);
    save();
    render();
    var said =
      text ||
      (files && files.length
        ? t("sentYou", { files: files.map(function (f) { return f.display_name; }).join(", ") })
        : "");
    live.textContent = m.name ? m.name + ": " + said : said;
  }

  function setStatus(text, opts) {
    status.textContent = "";
    if (!text) return;
    if (opts && typeof opts.onRetry === "function") {
      var span = el("span");
      span.textContent = text;
      status.appendChild(span);
      var retryBtn = el("button", "retry", { type: "button" });
      retryBtn.textContent = t("retry");
      retryBtn.addEventListener("click", opts.onRetry);
      status.appendChild(retryBtn);
    } else {
      status.textContent = text;
    }
  }

  var busy = false;
  var cooling = false;
  var hintTimer = null;
  var hintText = "";
  var MAX_HINT_MS = 300000;
  function applySendDisabled() {
    sendBtn.disabled = busy || cooling;
  }
  function setBusy(b) {
    busy = b;
    applySendDisabled();
    typing.hidden = !b;
    clearWaiting();
    if (b) {
      waitTimer = setTimeout(showWaiting, STILL_WORKING_MS);
      scrollDown();
    }
  }

  /* An answer can take up to a minute: after STILL_WORKING_MS without a word of it, say once that it is still
     coming. Gone as soon as the answer starts, arrives or fails. */
  var STILL_WORKING_MS = 15000;
  var waitTimer = null;
  function showWaiting() {
    waitTimer = null;
    if (!busy) return;
    var text = t("stillWorking");
    waiting.textContent = text;
    waiting.hidden = false;
    live.textContent = text;
    scrollDown();
  }
  function clearWaiting() {
    if (waitTimer !== null) {
      clearTimeout(waitTimer);
      waitTimer = null;
    }
    if (waiting.hidden) return;
    if (live.textContent === waiting.textContent) live.textContent = "";
    waiting.hidden = true;
    waiting.textContent = "";
  }

  /* A Retry-After hint carried by an answered response or a customer stream frame: show the localized wait,
     disable sending, and clear both when the interval elapses. Invalid/non-positive hints are ignored. */
  function hintMsFromSeconds(seconds) {
    if (typeof seconds !== "number" || !isFinite(seconds) || seconds <= 0) return null;
    return Math.min(seconds * 1000, MAX_HINT_MS);
  }
  function applyRetryHintMs(ms) {
    if (typeof ms !== "number" || !isFinite(ms) || ms <= 0) return false;
    var bounded = Math.min(ms, MAX_HINT_MS);
    var seconds = Math.max(1, Math.ceil(bounded / 1000));
    var msg = t("rateLimitedWait", { seconds: seconds });
    cooling = true;
    hintText = msg;
    applySendDisabled();
    setStatus(msg);
    if (hintTimer !== null) {
      clearTimeout(hintTimer);
      hintTimer = null;
    }
    hintTimer = setTimeout(function () {
      hintTimer = null;
      cooling = false;
      hintText = "";
      applySendDisabled();
      if (status.textContent === msg) setStatus("");
    }, bounded);
    return true;
  }
  function applyRetryHintSeconds(seconds) {
    var ms = hintMsFromSeconds(seconds);
    return ms === null ? false : applyRetryHintMs(ms);
  }
  /* Retry-After header on a 200 answered response (in-process JSON/SSE), as ms. Null when absent/invalid. */
  function answeredHeaderHintMs(res) {
    if (!res || res.status !== 200 || !res.ok) return null;
    if (!res.headers || typeof res.headers.get !== "function") return null;
    var parsed = parseRetryAfter(res.headers.get("retry-after"), Date.now());
    if (parsed === null || parsed <= 0) return null;
    return Math.min(parsed, MAX_HINT_MS);
  }

  function setOpen(open, quiet) {
    state.open = open;
    panel.hidden = !open;
    launcher.setAttribute("aria-expanded", open ? "true" : "false");
    launcher.setAttribute("aria-label", open ? t("closeChat") : t("openChat"));
    save();
    if (open) {
      render();
      if (!quiet) input.focus();
      /* The session (and the display it carries) is opened when the chat is, not on every page view. */
      if (!state.session) ensureSession();
    } else if (!quiet) {
      launcher.focus();
    }
  }

  // ---- transport ------------------------------------------------------------------------------------------------
  function messageFor(code, httpStatus) {
    if (httpStatus === 429 || code === "rate_limited") return t("errRateLimited");
    if (code === "not_available") return t("errNotAvailable");
    if (code === "timeout") return t("errTimeout");
    if (code === "session_blocked") return t("errPaused");
    if (code === "turnstile_failed" || code === "turnstile_required") return t("errVerify");
    if (httpStatus === 504 || httpStatus === 524) return t("errTimeout");
    if (httpStatus === 0 || httpStatus === 503) return t("errUnreachable");
    return t("errGeneric");
  }

  /* The HTTP status the JSON route answered for a public error code. An SSE `error` frame carries only the code,
     so map it back to keep transient(), the pending message id and messageFor() identical to the JSON path. */
  function errorFrameStatus(code) {
    if (code === "unavailable" || code === "not_available") return 503;
    if (code === "rate_limited") return 429;
    if (code === "timeout") return 504;
    if (
      code === "session_invalid" ||
      code === "widget_unknown" ||
      code === "assertion_invalid" ||
      code === "assertion_replayed"
    )
      return 401;
    if (code === "session_blocked" || code === "origin_not_allowed" || code === "invalid_token") return 403;
    if (code === "not_found") return 404;
    if (code === "attachment_quota" || code === "too_large") return 413;
    if (code === "invalid_attachments" || code === "too_many_attachments") return 422;
    /* an unmapped core refusal was a 502 `upstream_error` on the JSON path; keep it retryable */
    return 502;
  }

  /* Parse one SSE block ("event: x\ndata: y"); returns {event, data} or null for comments / empty blocks. */
  function parseBlock(block) {
    var ev = "message";
    var data = [];
    var lines = block.split(/\r?\n/);
    for (var i = 0; i < lines.length; i++) {
      var line = lines[i];
      if (!line || line.charAt(0) === ":") continue;
      var idx = line.indexOf(":");
      var field = idx === -1 ? line : line.slice(0, idx);
      var value = idx === -1 ? "" : line.slice(idx + 1);
      if (value.charAt(0) === " ") value = value.slice(1);
      if (field === "event") ev = value;
      else if (field === "data") data.push(value);
    }
    if (!data.length) return null;
    var parsed = null;
    try {
      parsed = JSON.parse(data.join("\n"));
    } catch (e) {
      parsed = null;
    }
    return { event: ev, data: parsed };
  }

  async function readStream(res, onDelta) {
    /* Resolves to {done: true, ...} or {error: code}. The core-backed stream's `done` frame carries the same public
       fields as the JSON route's answer (status, kind, conversation_id, token, citations, retry_after_s); the
       in-process stream's carries citations/retry_after_s only. */
    var handle = function (frame) {
      if (!frame) return null;
      if (frame.event === "delta" && frame.data && typeof frame.data.text === "string") {
        onDelta(frame.data.text);
        return null;
      }
      if (frame.event === "done") {
        var d = frame.data || {};
        return {
          done: true,
          citations: Array.isArray(d.citations) ? d.citations : [],
          retryAfterS: typeof d.retry_after_s === "number" ? d.retry_after_s : null,
          conversationId: typeof d.conversation_id === "string" && d.conversation_id ? d.conversation_id : null,
          token: typeof d.token === "string" && d.token ? d.token : null,
          kind: d.kind === "csat_request" || d.kind === "handover_notice" ? d.kind : null,
          status: typeof d.status === "string" ? d.status : null
        };
      }
      if (frame.event === "error")
        return {
          error: (frame.data && frame.data.code) || "error",
          retryAfterS: frame.data && typeof frame.data.retry_after_s === "number" ? frame.data.retry_after_s : null
        };
      return null;
    };
    var buf = "";
    var outcome = null;
    var drain = function (final) {
      var parts = buf.split(/\r?\n\r?\n/);
      buf = final ? "" : parts.pop();
      for (var i = 0; i < parts.length && !outcome; i++) outcome = handle(parseBlock(parts[i]));
    };
    if (res.body && typeof res.body.getReader === "function" && typeof TextDecoder !== "undefined") {
      var reader = res.body.getReader();
      var decoder = new TextDecoder();
      while (!outcome) {
        var chunk = await reader.read();
        if (chunk.done) break;
        buf += decoder.decode(chunk.value, { stream: true });
        drain(false);
      }
      if (!outcome) {
        buf += decoder.decode();
        drain(true);
      }
      try {
        reader.cancel();
      } catch (e) {
        /* already closed */
      }
    } else {
      buf = await res.text();
      drain(true);
    }
    return outcome || { error: "upstream_error" };
  }

  // ---- later messages (B12) -------------------------------------------------------------------------------------
  var events = null;
  function convUrl(what) {
    return base + "/api/webchat/conversations/" + state.conv + "/" + what;
  }

  /* Every conversation read proves the conversation (its token) and the session, both in headers, never in a URL. */
  function convHeaders() {
    var h = {};
    if (state.token) h["x-webchat-token"] = state.token;
    if (state.session) h.authorization = "Bearer " + state.session;
    return h;
  }

  function closeEvents() {
    if (events) {
      try {
        events.close();
      } catch (e) {
        /* already closed */
      }
      events = null;
    }
  }

  function handleStreamEvent(event, data, eventId) {
    if (event === "sign_in") {
      /* a signed-in customer is never prompted, and never told to sign in */
      if (state.identified) return;
      var s = null;
      try {
        s = JSON.parse(data);
      } catch (err) {
        s = null;
      }
      state.needSignIn = true;
      if (s && typeof s.url === "string" && signInHref(s.url)) state.signIn = s.url;
      save();
      applySignIn();
      live.textContent = t("signInText");
      return;
    }
    if (event !== "message") return;
    var d = null;
    try {
      d = JSON.parse(data);
    } catch (err) {
      d = null;
    }
    if (d && typeof d.retry_after_s === "number") applyRetryHintSeconds(d.retry_after_s);
    if (d && d.kind === "surface" && Array.isArray(d.surface)) {
      if (SURF && SURF.applyEnvelopes(state.surfaces, d.surface)) {
        save();
        render();
      }
      return;
    }
    var files = d ? cleanRefs(d.attachments) : [];
    if (!d || typeof d.text !== "string" || (!d.text && !files.length)) return;
    var msgId =
      typeof d.id === "string" && d.id
        ? d.id
        : typeof eventId === "string" && eventId
          ? eventId
          : null;
    var kind = d.kind === "handover_notice" ? "handover_notice" : d.kind === "csat_request" ? "csat_request" : "text";
    var eta = typeof d.eta_minutes === "number" ? d.eta_minutes : undefined;
    receive(d.text, kind, d.name, files, Array.isArray(d.citations) ? d.citations : undefined, {
      id: msgId,
      etaMinutes: eta
    });
  }

  function openEvents() {
    if (events || !state.conv || !state.token || typeof window.fetch !== "function") return;
    var client = window.NonAgenticWebchatStream;
    if (!client) return;
    events = client.open({
      url: function (lastId) {
        var u = convUrl("events");
        return lastId ? u + "?last_event_id=" + encodeURIComponent(lastId) : u;
      },
      headers: convHeaders,
      fetch: window.fetch.bind(window),
      onEvent: function (ev) {
        handleStreamEvent(ev.event, ev.data, ev.id);
      },
      onFatal: function () {
        /* 401/403/404 is refused for good; the next send/resume opens a fresh stream */
        events = null;
      }
    });
  }

  /* A history read that got no usable answer (offline, or an edge replica of the previous release during a rollout)
     is read again after 1, 2, 4, 8, 16 and 30 s. */
  var HISTORY_RETRIES = 6;
  var historyTimer = null;
  function retryHistory(attempt) {
    clearTimeout(historyTimer);
    if (attempt >= HISTORY_RETRIES) return;
    historyTimer = setTimeout(function () {
      resume(attempt + 1);
    }, Math.min(30000, 1000 * Math.pow(2, attempt)));
  }

  /* After a reload: replace the local turns with the stored conversation, then listen. */
  async function resume(attempt) {
    attempt = attempt || 0;
    clearTimeout(historyTimer);
    if (!state.conv || !state.token) return;
    var conv = state.conv;
    var newest = state.messages[state.messages.length - 1];
    /* surfaces are updated in place, so compare their content */
    var cards = attempt ? JSON.stringify(state.surfaces) : null;
    try {
      var res = await fetch(convUrl("messages"), { mode: "cors", credentials: "omit", headers: convHeaders() });
      if (res.ok) {
        var j = await res.json();
        if (attempt) {
          if (state.conv !== conv) return;
          /* the visitor wrote, or an answer or a card came in meanwhile: this read may lack it, so read again */
          if (
            busy ||
            state.messages[state.messages.length - 1] !== newest ||
            JSON.stringify(state.surfaces) !== cards
          )
            return retryHistory(attempt);
        }
        /* the admin's current customer-files switch (the edge adds it to every history read) */
        if (j && j.attachments === false && state.attach !== false) filesTurnedOff(true);
        else if (j && j.attachments === true && state.attach === false) {
          state.attach = true;
          save();
          renderChips();
        }
        if (j && Array.isArray(j.messages) && j.messages.length) {
          dropBlobs();
          state.messages = j.messages
            .filter(function (m) {
              return m && typeof m.text === "string" && (m.text || cleanRefs(m.attachments).length);
            })
            .map(function (m) {
              var out = { role: m.role === "customer" || m.role === "user" ? "user" : "assistant", text: m.text };
              var refs = cleanRefs(m.attachments);
              if (refs.length) out.attachments = refs;
              if (typeof m.id === "string" && m.id) out.id = m.id;
              if (m.kind === "handover_notice" || m.kind === "csat_request") out.kind = m.kind;
              if (m.kind === "csat_request" || m.csat) out.csat = true;
              var cites = cleanCitations(m.citations);
              if (cites.length) out.citations = cites;
              if (typeof m.name === "string" && m.name) out.name = m.name.slice(0, 80);
              if (typeof m.eta_minutes === "number" && isFinite(m.eta_minutes) && m.eta_minutes > 0)
                out.eta_minutes = m.eta_minutes;
              return out;
            })
            .slice(-KEEP);
        }
        /* The stored A2UI surfaces replay first, like the stream does on connect, so a reloaded tab paints the
           cards the visitor had (a surface deleted before the reload is simply absent). */
        if (j && Array.isArray(j.surfaces) && SURF) {
          var nextSurfaces = {};
          for (var si = 0; si < j.surfaces.length; si++) {
            var sf = j.surfaces[si];
            if (!sf || typeof sf.surfaceId !== "string" || !sf.surfaceId || !Array.isArray(sf.operations)) continue;
            SURF.applyEnvelopes(nextSurfaces, sf.operations);
          }
          state.surfaces = nextSurfaces;
        }
        save();
        render();
      } else if (res.status === 403 || res.status === 401) {
        var refused = await failureOf(res);
        if (state.conv !== conv) return;
        /* a replica of the previous release does not know the header: ask again before giving the conversation up */
        if (refused.code === "invalid_token" && attempt < HISTORY_RETRIES) return retryHistory(attempt);
        /* a refused conversation token, or a session that ended or was blocked: the conversation is over, and so is
           its stream (a retried read runs beside an open one) */
        closeEvents();
        state.conv = null;
        state.token = null;
        /* a 401 is the session itself (ended, or its channel moved env on publish): the next message opens a new one */
        if (res.status === 401) state.session = null;
        save();
        return;
      }
    } catch (e) {
      /* history is best effort: keep the local turns meanwhile */
      if (state.conv === conv) retryHistory(attempt);
    }
    openEvents();
  }

  function messageId() {
    return randomId().slice(0, 32);
  }

  async function failureOf(res) {
    var code = null;
    var siteKey = null;
    try {
      var j = await res.json();
      code = j && j.error && j.error.code;
      siteKey = j && j.error && typeof j.error.site_key === "string" ? j.error.site_key : null;
    } catch (e) {
      code = null;
    }
    return { code: code, status: res.status, siteKey: siteKey };
  }

  /* Retry-After as milliseconds: delay-seconds or an HTTP-date. Null when absent or malformed. */
  var MAX_RETRY_AFTER_MS = 60000;
  var DEFAULT_RETRY_MS = 1000;
  function parseRetryAfter(value, nowMs) {
    if (typeof value !== "string") return null;
    var v = value.trim();
    if (!v) return null;
    if (/^[0-9]+$/.test(v)) {
      var seconds = Number(v);
      return isFinite(seconds) ? seconds * 1000 : null;
    }
    var when = Date.parse(v);
    if (isNaN(when)) return null;
    var now = typeof nowMs === "number" ? nowMs : Date.now();
    return Math.max(0, when - now);
  }

  /* The wait a 429/503 response asks for (capped at 60 s); a 429 without a usable header waits the 1 s default. */
  function retryAfterMs(res) {
    if (!res || (res.status !== 429 && res.status !== 503)) return null;
    var header =
      res.headers && typeof res.headers.get === "function" ? res.headers.get("retry-after") : null;
    var parsed = parseRetryAfter(header, Date.now());
    if (parsed === null) return res.status === 429 ? DEFAULT_RETRY_MS : null;
    return Math.min(parsed, MAX_RETRY_AFTER_MS);
  }

  function waitMs(ms) {
    return new Promise(function (resolve) {
      setTimeout(resolve, ms);
    });
  }

  /* Show the localized wait, sleep once, and let the caller retry the same request (same message_id/body). */
  async function waitIfRateLimited(res, alreadyRetried) {
    if (alreadyRetried) return false;
    var ms = retryAfterMs(res);
    if (ms === null) return false;
    var seconds = Math.max(1, Math.ceil(ms / 1000));
    var msg = t("rateLimitedWait", { seconds: seconds });
    setStatus(msg);
    await waitMs(ms);
    if (status.textContent === msg) setStatus("");
    return true;
  }

  async function postSession(body, rateRetried) {
    var res;
    try {
      res = await fetch(SESSIONS, {
        method: "POST",
        mode: "cors",
        credentials: "omit",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body)
      });
    } catch (e) {
      return { network: true };
    }
    if (await waitIfRateLimited(res, rateRetried)) return postSession(body, true);
    return { res: res };
  }

  /* Open a session unless one is held; null on success, else the failure. Concurrent callers share one request. */
  var opening = null;
  var epoch = 0;
  function ensureSession() {
    if (state.session) return Promise.resolve(null);
    if (!opening) {
      var p = startSession().then(function (f) {
        if (opening === p) opening = null;
        return f;
      });
      opening = p;
    }
    return opening;
  }

  /* A reload keeps the session token but never the customer's name (it is not stored). Ask the edge for the
   * session's own state so an identified visitor keeps the name greeting: no assertion is re-minted and nothing
   * new is stored. A session the platform no longer admits is dropped, so the visitor starts clean. */
  var restoring = false;
  async function restoreSession() {
    if (restoring || !state.session) return;
    restoring = true;
    try {
      var got = await postSession({ widget_key: key, session: state.session, locale: LOCALE }, false);
      if (got.network) return;
      var res = got.res;
      if (res.status === 401 || res.status === 403) {
        reset();
        return;
      }
      if (!res.ok) return;
      var j = null;
      try {
        j = await res.json();
      } catch (e) {
        j = null;
      }
      /* a session opened while this was in flight is newer than the answer */
      if (!j || typeof j.session_token !== "string" || j.session_token !== state.session) return;
      state.display = cleanDisplay(j.display);
      state.csat = j.csat_enabled !== false;
      state.attach = j.attachments !== false;
      state.identified = j.identified === true;
      state.name = state.identified ? cleanName(j.greeting_name) : null;
      state.signIn = typeof j.sign_in_url === "string" && signInHref(j.sign_in_url) ? j.sign_in_url : null;
      save();
      applyDisplay();
      render();
    } catch (e) {
      /* offline: the conversation is still restored; the name returns on the next load */
    } finally {
      restoring = false;
    }
  }

  /* B7: the host's assertion for the signed-in customer, or null. Asked per session open, held in a local only. */
  async function getAssertion() {
    var a = null;
    try {
      var cfg = window.nonagenticChat;
      if (cfg && typeof cfg.identity === "function") {
        a = await cfg.identity();
      } else if (IDENTITY_URL) {
        var res = await fetch(IDENTITY_URL, {
          method: "GET",
          credentials: "include",
          headers: { accept: "application/json" }
        });
        if (res.ok) {
          var j = await res.json();
          a = j && j.assertion;
        }
      }
    } catch (e) {
      a = null;
    }
    return typeof a === "string" && a.length > 0 && a.length <= MAX_ASSERTION ? a : null;
  }

  function assertionRefused(f) {
    return !!f && f.status === 401 && typeof f.code === "string" && f.code.indexOf("assertion_") === 0;
  }

  /* Ask the host who this is, open the session with it; a refused assertion is asked for once more; a second refusal
   * opens an anonymous session that offers sign-in. */
  async function startSession() {
    var a = await getAssertion();
    var f = await openSession(undefined, { assertion: a });
    if (a && assertionRefused(f)) {
      a = await getAssertion();
      if (a) f = await openSession(undefined, { assertion: a });
      if (assertionRefused(f)) f = await openSession(undefined, { assertion: null, signIn: true });
    }
    return f;
  }

  /* Drop the session and the conversation and start over, anonymous (the host's provider is asked again only with
   * {identify: true}); a session is opened at once when the chat is open. */
  function reset(opts) {
    epoch += 1;
    opening = null;
    closeEvents();
    state.session = null;
    state.conv = null;
    state.token = null;
    state.messages = [];
    state.surfaces = {};
    state.pending = null;
    state.identified = false;
    state.name = null;
    state.signIn = null;
    state.needSignIn = false;
    chips.forEach(function (c) {
      c.cancelled = true;
      if (c.xhr) c.xhr.abort();
    });
    chips = [];
    dropBlobs();
    renderChips();
    setBusy(false);
    setStatus("");
    save();
    render();
    if (!panel.hidden) {
      if (opts && opts.identify) {
        ensureSession();
      } else {
        var p = openSession(undefined, { assertion: null }).then(function (f) {
          if (opening === p) opening = null;
          return f;
        });
        opening = p;
      }
    }
  }

  /* Cloudflare's api.js, loaded once (explicit render); resolves window.turnstile or null. */
  var tsLoading = null;
  function loadTurnstile() {
    if (window.turnstile) return Promise.resolve(window.turnstile);
    if (!tsLoading) {
      tsLoading = new Promise(function (resolve) {
        var s = document.createElement("script");
        s.src = TURNSTILE_JS;
        s.async = true;
        s.onload = function () {
          resolve(window.turnstile || null);
        };
        s.onerror = function () {
          tsLoading = null;
          resolve(null);
        };
        document.head.appendChild(s);
      });
    }
    return tsLoading;
  }

  /* Render the challenge for `siteKey` in the panel; resolves the token, or null when it errors or expires. */
  var tsWidget = null;
  async function challenge(siteKey) {
    var ts = await loadTurnstile();
    if (!ts) return null;
    return new Promise(function (resolve) {
      var done = false;
      function finish(token) {
        if (done) return;
        done = true;
        if (tsWidget != null) {
          try {
            ts.remove(tsWidget);
          } catch (e) {
            /* already gone */
          }
          tsWidget = null;
        }
        tsBox.textContent = "";
        resolve(token);
      }
      tsBox.textContent = "";
      live.textContent = t("verifyPrompt");
      try {
        tsWidget = ts.render(tsBox, {
          sitekey: siteKey,
          action: "webchat",
          appearance: "interaction-only",
          callback: function (token) {
            finish(token);
          },
          "error-callback": function () {
            finish(null);
          },
          "expired-callback": function () {
            finish(null);
          },
          "timeout-callback": function () {
            finish(null);
          }
        });
      } catch (e) {
        finish(null);
      }
    });
  }

  /* Where the visitor opened the chat: the page URL (with UTM query, parsed by the API) and the
   * browser referrer. Sent only when a new session is created; a resume or message carries neither. */
  function attribution() {
    var a = {};
    try {
      if (location && location.href) a.page_url = String(location.href).slice(0, 1000);
    } catch (e) {}
    try {
      if (document && document.referrer) a.referrer = String(document.referrer).slice(0, 1000);
    } catch (e) {}
    return a;
  }

  async function openSession(token, ctx) {
    ctx = ctx || {};
    var ep = epoch;
    var attr = attribution();
    var body = {
      widget_key: key,
      turnstile_token: token || undefined,
      customer_assertion: ctx.assertion || undefined,
      page_url: attr.page_url,
      referrer: attr.referrer,
      locale: LOCALE
    };
    var got = await postSession(body, !!ctx.rateRetried);
    if (got.network) return { code: "network", status: 0 };
    var res = got.res;
    if (res.status === 428 && !token) {
      var f = await failureOf(res);
      var solved = f.siteKey ? await challenge(f.siteKey) : null;
      if (solved) {
        var opened = await openSession(solved, ctx);
        /* interaction-only Turnstile is invisible to a visitor who passes: say briefly that the check ran */
        if (!opened && !tsBox.firstChild) {
          tsBox.textContent = t("verified");
          setTimeout(function () {
            if (tsBox.textContent === t("verified")) tsBox.textContent = "";
          }, 4000);
        }
        return opened;
      }
      f = { code: "turnstile_failed", status: 403 };
      setStatus(messageFor(f.code, f.status));
      return f;
    }
    if (!res.ok) return failureOf(res);
    var j = null;
    try {
      j = await res.json();
    } catch (e) {
      j = null;
    }
    if (!j || typeof j.session_token !== "string" || !j.session_token) return { code: "upstream_error", status: 502 };
    /* a reset while this was in flight: that session belongs to the dropped conversation */
    if (ep !== epoch) return { code: "superseded", status: 0 };
    state.session = j.session_token;
    state.display = cleanDisplay(j.display);
    state.csat = j.csat_enabled !== false;
    /* the admin's setting: customer files off hides the paperclip (an older edge that does not say means on) */
    state.attach = j.attachments !== false;
    state.identified = j.identified === true;
    state.name = state.identified ? cleanName(j.greeting_name) : null;
    state.signIn = typeof j.sign_in_url === "string" && signInHref(j.sign_in_url) ? j.sign_in_url : null;
    state.needSignIn = !!ctx.signIn && !!state.signIn;
    save();
    applyDisplay();
    render();
    return null;
  }

  /* One POST of the pending message; a refused session (401) is replaced once and the message resent, and a 429/503
     with Retry-After waits and retries once with the same message_id. */
  async function post(text, id, retried, ids, rateRetried) {
    var f = await ensureSession();
    if (f) return { failure: f };
    var res;
    try {
      res = await fetch(API, {
        method: "POST",
        mode: "cors",
        credentials: "omit",
        headers: { "content-type": "application/json", authorization: "Bearer " + state.session },
        body: JSON.stringify({
          widget_key: key,
          visitor_id: state.visitor,
          messages: state.messages.slice(-SEND_LAST).map(function (m) {
            return { role: m.role, text: m.text };
          }),
          stream: true,
          conversation_id: state.conv || undefined,
          token: state.token || undefined,
          message_id: id,
          attachments: ids && ids.length ? ids : undefined,
          locale: LOCALE
        })
      });
    } catch (e) {
      return { failure: { code: "network", status: 0 } };
    }
    if (res.status === 401 && !retried) {
      /* One session = one conversation: a new session starts a new one. */
      state.session = null;
      state.conv = null;
      state.token = null;
      closeEvents();
      save();
      return post(text, id, true, ids, rateRetried);
    }
    if (await waitIfRateLimited(res, rateRetried)) return post(text, id, retried, ids, true);
    return { res: res };
  }

  /* Transient failures keep the pending message (and its id) for the resend. */
  function transient(f) {
    return (
      f.status === 0 ||
      f.status === 429 ||
      f.status === 502 ||
      f.status === 503 ||
      f.status === 504 ||
      f.status === 524
    );
  }

  /* `opts.files`: send the ready files as a message of their own (the follow-up of a first message). */
  async function send(preset, opts) {
    var typed = preset == null;
    var withFiles = typed || !!(opts && opts.files);
    var text = (typed ? input.value : preset).trim();
    var waiting = chips.some(function (c) {
      return c.status !== "ready" && c.status !== "queued";
    });
    var ready = chips.filter(function (c) {
      return c.status === "ready";
    });
    if (busy) return;
    if (cooling) {
      if (hintText) setStatus(hintText);
      return;
    }
    if (typed && waiting) {
      setStatus(t("waitForFile"));
      return;
    }
    /* a message of only files says what it is, never an id or a file name */
    if (!text && withFiles && ready.length) {
      text = ready.every(function (c) {
        return c.ref.media_type.indexOf("image/") === 0;
      })
        ? "(photo)"
        : "(file)";
    }
    if (!text) {
      if (typed && chips.some(function (c) { return c.status === "queued"; }))
        setStatus(t("writeFirst"));
      return;
    }
    var sentRefs = withFiles ? ready.map(function (c) { return c.ref; }) : [];
    var sentIds = sentRefs.map(function (r) { return r.id; });
    if (text.length > MAX_CHARS) text = text.slice(0, MAX_CHARS);
    var id = state.pending && state.pending.text === text ? state.pending.id : messageId();
    state.pending = { text: text, id: id };
    setStatus("");
    var mine = { role: "user", text: text };
    if (sentRefs.length) mine.attachments = sentRefs;
    state.messages.push(mine);
    if (typed) input.value = "";
    save();
    render();
    setBusy(true);

    var answer = null;
    var answerText = "";
    var citations = [];
    var answerKind = "text";
    var answerId = null;
    var etaMinutes = undefined;
    var failure = null;
    var handled = false;
    var duplicate = false;
    var retryHintMs = null;
    var sent = await post(text, id, false, sentIds, false);
    try {
      var res = sent.res;
      if (sent.failure) {
        failure = sent.failure;
      } else if (!res.ok) {
        failure = await failureOf(res);
        if (res.status === 403 && failure.code === "invalid_token") {
          state.conv = null;
          state.token = null;
        }
      } else if ((res.headers.get("content-type") || "").indexOf("application/json") === 0) {
        /* B12: the core answer, {status, text, conversation_id, token}; later messages come over SSE. */
        var r = await res.json();
        if (r && r.conversation_id && r.token) {
          state.conv = r.conversation_id;
          state.token = r.token;
        }
        if (r && typeof r.text === "string" && r.text) answerText = r.text;
        if (r && Array.isArray(r.citations)) citations = r.citations;
        if (r && (r.kind === "csat_request" || r.kind === "handover_notice")) answerKind = r.kind;
        if (r && typeof r.id === "string" && r.id) answerId = r.id;
        else if (r && typeof r.message_id === "string" && r.message_id) answerId = r.message_id;
        if (r && typeof r.eta_minutes === "number") etaMinutes = r.eta_minutes;
        if (r && typeof r.retry_after_s === "number") retryHintMs = hintMsFromSeconds(r.retry_after_s);
        duplicate = !!(r && r.status === "duplicate");
        handled = true;
      } else {
        var outcome = await readStream(res, function (delta) {
          clearWaiting();
          if (!answer) {
            answer = bubble("assistant", "");
            list.insertBefore(answer, typing);
          }
          answerText += delta;
          markdown(answer, answerText);
          scrollDown();
        });
        if (outcome.error) {
          failure = { code: outcome.error, status: errorFrameStatus(outcome.error) };
        } else {
          handled = true;
          if (outcome.conversationId && outcome.token) {
            state.conv = outcome.conversationId;
            state.token = outcome.token;
          }
          if (Array.isArray(outcome.citations)) citations = outcome.citations;
          if (outcome.kind) answerKind = outcome.kind;
          duplicate = outcome.status === "duplicate";
        }
        if (typeof outcome.retryAfterS === "number") retryHintMs = hintMsFromSeconds(outcome.retryAfterS);
      }
      if (!failure && retryHintMs === null && res && res.ok) retryHintMs = answeredHeaderHintMs(res);
    } catch (e) {
      failure = { code: "network", status: 0 };
    }

    setBusy(false);
    if (!failure || !transient(failure)) state.pending = null;
    /* the files left with the message; a message taken back keeps them for the resend */
    if (sentRefs.length && (!failure || answerText || handled)) {
      chips = chips.filter(function (c) {
        return sentRefs.indexOf(c.ref) < 0;
      });
      renderChips();
    }
    if (failure) {
      if (!answerText && !handled) {
        /* Nothing answered: take the message back so it can be sent again (with the same id if transient). */
        state.messages.pop();
        if (typed && !input.value) input.value = text;
      }
      var canRetry = transient(failure) || failure.code === "timeout";
      setStatus(
        messageFor(failure.code, failure.status),
        canRetry
          ? {
              onRetry: function () {
                if (busy) return;
                if (!input.value && state.pending) input.value = state.pending.text;
                send();
              }
            }
          : null
      );
    }
    save();
    if (answerText)
      receive(answerText, answerKind, undefined, undefined, citations, {
        id: answerId,
        etaMinutes: etaMinutes
      });
    else render();
    input.focus();
    if (retryHintMs !== null) applyRetryHintMs(retryHintMs);
    /* A resend whose first answer was lost comes back `duplicate`: the stored history holds that answer. */
    if (duplicate) resume();
    else openEvents();
    if (!failure) drainQueued();
  }

  /* One POST of a rendered card's action; the edge validates it against this conversation's stored surface and
     runs the turn with the action's typed context (A2UI 1.0). */
  async function postAction(action, id, retried, rateRetried) {
    if (cooling) {
      if (hintText) setStatus(hintText);
      return { failure: null, cooling: true };
    }
    var f = await ensureSession();
    if (f) return { failure: f };
    var res;
    try {
      res = await fetch(API, {
        method: "POST",
        mode: "cors",
        credentials: "omit",
        headers: { "content-type": "application/json", authorization: "Bearer " + state.session },
        body: JSON.stringify({
          widget_key: key,
          visitor_id: state.visitor,
          messages: [],
          stream: true,
          conversation_id: state.conv || undefined,
          token: state.token || undefined,
          message_id: id,
          action: action,
          locale: LOCALE
        })
      });
    } catch (e) {
      return { failure: { code: "network", status: 0 } };
    }
    if (res.status === 401 && !retried) {
      state.session = null;
      state.conv = null;
      state.token = null;
      closeEvents();
      save();
      return postAction(action, id, true, rateRetried);
    }
    if (await waitIfRateLimited(res, rateRetried)) return postAction(action, id, retried, true);
    return { res: res };
  }

  function handleSurfaceAction(ev) {
    if (!ev || typeof ev.name !== "string" || !ev.name) return;
    if (busy) return;
    var action = {
      surfaceId: ev.surfaceId,
      name: ev.name,
      sourceComponentId: ev.sourceComponentId,
      context: ev.context && typeof ev.context === "object" ? ev.context : {},
      timestamp: new Date().toISOString()
    };
    if (typeof ev.userMessage === "string" && ev.userMessage) action.userMessage = ev.userMessage;
    var id = messageId();
    setStatus("");
    setBusy(true);
    (async function () {
      var answerText = "";
      var citations = [];
      var answerKind = "text";
      var answerId = null;
      var etaMinutes = undefined;
      var failure = null;
      var duplicate = false;
      var handled = false;
      var retryHintMs = null;
      var sent = await postAction(action, id, false, false);
      if (sent && sent.cooling) {
        setBusy(false);
        return;
      }
      try {
        var res = sent.res;
        if (sent.failure) {
          failure = sent.failure;
        } else if (!res.ok) {
          failure = await failureOf(res);
        } else if ((res.headers.get("content-type") || "").indexOf("application/json") === 0) {
          var r = await res.json();
          if (r && r.conversation_id && r.token) {
            state.conv = r.conversation_id;
            state.token = r.token;
          }
          if (r && typeof r.text === "string" && r.text) answerText = r.text;
          if (r && Array.isArray(r.citations)) citations = r.citations;
          if (r && (r.kind === "csat_request" || r.kind === "handover_notice")) answerKind = r.kind;
          if (r && typeof r.id === "string" && r.id) answerId = r.id;
          else if (r && typeof r.message_id === "string" && r.message_id) answerId = r.message_id;
          if (r && typeof r.eta_minutes === "number") etaMinutes = r.eta_minutes;
          if (r && typeof r.retry_after_s === "number") retryHintMs = hintMsFromSeconds(r.retry_after_s);
          duplicate = !!(r && r.status === "duplicate");
          handled = true;
        } else {
          var outcome = await readStream(res, function (delta) {
            clearWaiting();
            answerText += delta;
            scrollDown();
          });
          if (outcome.error) {
            failure = { code: outcome.error, status: errorFrameStatus(outcome.error) };
          } else {
            handled = true;
            if (outcome.conversationId && outcome.token) {
              state.conv = outcome.conversationId;
              state.token = outcome.token;
            }
            if (Array.isArray(outcome.citations)) citations = outcome.citations;
            if (outcome.kind) answerKind = outcome.kind;
            duplicate = outcome.status === "duplicate";
          }
          if (typeof outcome.retryAfterS === "number") retryHintMs = hintMsFromSeconds(outcome.retryAfterS);
        }
        if (!failure && retryHintMs === null && res && res.ok) retryHintMs = answeredHeaderHintMs(res);
      } catch (e) {
        failure = { code: "network", status: 0 };
      }
      setBusy(false);
      save();
      if (failure) {
        setStatus(messageFor(failure.code, failure.status));
        if (!transient(failure)) render();
        /* keep the card: an action failure is shown as a status line, never as a fake answer */
        if (failure.code === "unknown_surface_action" || failure.code === "a2ui_action_malformed") {
          state.surfaces = {};
          render();
        }
        /* the error frame's retry_after_s hint is applied on failure too, as in send() */
        if (retryHintMs !== null) applyRetryHintMs(retryHintMs);
        return;
      }
      if (answerText)
        receive(answerText, answerKind, undefined, undefined, citations, {
          id: answerId,
          etaMinutes: etaMinutes
        });
      else render();
      if (retryHintMs !== null) applyRetryHintMs(retryHintMs);
      if (duplicate) resume();
      else openEvents();
    })();
  }

  // ---- events ---------------------------------------------------------------------------------------------------
  launcher.addEventListener("click", function () {
    setOpen(panel.hidden);
  });
  closeBtn.addEventListener("click", function () {
    setOpen(false);
  });
  panel.addEventListener("keydown", function (e) {
    if (e.key === "Escape") {
      e.preventDefault();
      setOpen(false);
    }
  });
  attachBtn.addEventListener("click", function () {
    if (!attachBtn.disabled) fileInput.click();
  });
  fileInput.addEventListener("change", function () {
    var picked = Array.prototype.slice.call(fileInput.files || []);
    fileInput.value = "";
    addFiles(picked);
  });
  input.addEventListener("keydown", function (e) {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      send();
    }
  });
  form.addEventListener("submit", function (e) {
    e.preventDefault();
    send();
  });

  /* The host's own object (it may hold `identity`) gains `reset` and the open/close controls; any host element
     matching the opener selector (`[data-open-chat]` by default, overridable on the script tag with `data-attr`,
     or the legacy `.cb-open` class) opens the chat. */
  var hostHandlers = {};
  function emitHost(name) {
    var fns = hostHandlers[name];
    if (!fns) return;
    for (var i = 0; i < fns.length; i++) {
      try {
        fns[i]();
      } catch (e) {
        /* a host callback never breaks the widget */
      }
    }
  }
  try {
    var cfg = window.nonagenticChat;
    if (!cfg || typeof cfg !== "object") cfg = window.nonagenticChat = {};
    cfg.reset = reset;
    cfg.open = function () {
      setOpen(true);
    };
    cfg.close = function () {
      setOpen(false);
    };
    cfg.toggle = function () {
      setOpen(panel.hidden);
    };
    cfg.on = function (name, fn) {
      if (typeof name !== "string" || typeof fn !== "function") return;
      if (!hostHandlers[name]) hostHandlers[name] = [];
      hostHandlers[name].push(fn);
    };
    cfg.off = function (name, fn) {
      var fns = hostHandlers[name];
      if (!fns) return;
      hostHandlers[name] = fns.filter(function (f) {
        return f !== fn;
      });
    };
  } catch (e) {
    /* a frozen host object: the widget still works without the host API */
  }
  document.addEventListener(
    "click",
    function (e) {
      var t = e.target;
      if (!t || typeof t.closest !== "function") return;
      var opener = t.closest(OPEN_SELECTOR);
      if (!opener) return;
      e.preventDefault();
      setOpen(true);
    },
    false
  );
  var origSetOpen = setOpen;
  setOpen = function (open, quiet) {
    var before = panel.hidden;
    origSetOpen(open, quiet);
    if (before !== panel.hidden) emitHost(panel.hidden ? "close" : "open");
  };

  function mount() {
    document.body.appendChild(host);
    applyDisplay();
    if (state.open) setOpen(true, true);
    else render();
    restoreSession();
    resume();
  }
  if (document.body) mount();
  else document.addEventListener("DOMContentLoaded", mount);
})();
