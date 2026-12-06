//! Onboarding when the bot is added to a group.
//!
//! Sent after the chat row is committed, in the chat's language. Best
//! effort: a failed send is logged and the bot works without the greeting.
//! Logs carry only the chat id and codes.

use teloxide::types::ChatId;

use crate::handlers::Deps;
use crate::i18n::{self, Key, Lang};
use crate::storage::Storage;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// Text of the onboarding message.
pub fn onboarding_text(lang: Lang) -> Html {
    Html::text(&i18n::t(lang, Key::OnboardingText, &[]))
}

/// Keyboard of the onboarding message: \[Добавить\] \[Импорт\] / \[Настройки\].
pub fn onboarding_keyboard(lang: Lang) -> InlineKeyboard {
    let button = |key: Key, data: CallbackData| InlineButton::new(i18n::t(lang, key, &[]), data);
    InlineKeyboard::new()
        .row([
            button(Key::MenuAdd, CallbackData::Add),
            button(Key::IoImportButton, CallbackData::Import),
        ])
        .row([button(Key::MenuSettings, CallbackData::Settings)])
}

/// Sends the onboarding message to `chat` in `lang`; failures are logged,
/// never returned.
pub async fn send_onboarding<S: Storage>(deps: &Deps<S>, chat: ChatId, lang: Lang) {
    let options = SendOptions::new().keyboard(onboarding_keyboard(lang));
    match deps
        .telegram
        .send_text(chat, &onboarding_text(lang), options)
        .await
    {
        Ok(_) => tracing::info!(
            event = "onboarding_sent",
            chat_id = chat.0,
            "onboarding message sent"
        ),
        Err(error) => tracing::warn!(
            event = "onboarding_failed",
            chat_id = chat.0,
            error_code = error.code(),
            "onboarding message could not be sent, error code {}",
            error.code()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::callback::MAX_CALLBACK_DATA_LEN;

    #[test]
    fn message_has_add_hint_and_three_buttons() {
        for lang in Lang::ALL {
            let text = onboarding_text(lang).plain_text();
            assert!(text.contains("/add"), "{text}");
            assert!(text.contains("18.03"), "{text}");
            let keyboard = onboarding_keyboard(lang);
            let data: Vec<CallbackData> = keyboard.buttons().map(|b| b.data().clone()).collect();
            assert_eq!(
                data,
                vec![
                    CallbackData::Add,
                    CallbackData::Import,
                    CallbackData::Settings
                ]
            );
            for button in keyboard.buttons() {
                assert!(button.data().encode().len() <= MAX_CALLBACK_DATA_LEN);
            }
        }
        assert!(onboarding_text(Lang::Ru)
            .plain_text()
            .contains("Имя, ДД.ММ"));
    }
}
