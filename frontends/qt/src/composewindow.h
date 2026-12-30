// Composer with three editor modes: plain text, Markdown (with preview) and
// HTML (rich text). Building the message, format conversions, signing and
// encryption all happen in Rust.
#pragma once

#include "core.h"

#include <QWidget>

class QAction;
class QCheckBox;
class QComboBox;
class QLabel;
class QLineEdit;
class QListWidget;
class QPlainTextEdit;
class QStackedWidget;
class QTextBrowser;
class QTextCharFormat;
class QTextEdit;
class QTimer;
class QToolBar;

namespace tern {

// Quit with the last window, but not while a hidden composer is still sending
// or saving. Replaces Qt's own rule, which only looks at visible windows.
void quitWithLastWindow();
// The main window is hidden in the system tray: don't quit without it.
void setHiddenInTray(bool hidden);
bool isHiddenInTray();
// Quit unless a window is left, see above. For when no window was closed.
void quitIfNoWindow();

class ComposeWindow : public QWidget {
    Q_OBJECT
public:
    explicit ComposeWindow(const ffi::Draft &draft, QWidget *parent = nullptr);

    // The saved draft being edited, if any.
    Key draftMessage() const { return Key::from(m_draft.draft_message); }

    // Waiting for the core to build the message (hidden meanwhile).
    bool busy() const { return m_pending != 0; }

protected:
    void closeEvent(QCloseEvent *event) override;

private:
    void send();
    // Save to the Drafts folder; `thenClose` once it worked.
    void saveDraft(bool thenClose);
    void draftSaved(const QString &error, const Key &message);
    // The message as it is now.
    ffi::Draft currentDraft() const;
    // Something changed: autosave soon.
    void touched();
    // Sent or saved: close for good.
    void finish();
    void addAttachment(const QString &path);
    void addAttachments();
    void accountChanged();
    // Encrypt on when the core says so for these recipients, until the user
    // toggles it. The tooltip names those without a key.
    void checkRecipientKeys();
    // The text differs from the template (signature, quote).
    bool bodyModified() const { return body() != m_initialBody; }
    // Anything differs from what was opened or last saved.
    bool modified() const;
    void setUnmodified();

    // Editor modes.
    ffi::BodyFormat format() const { return m_format; }
    QString body() const;
    void setBody(const QString &body, ffi::BodyFormat format);
    void formatSelected(int index);
    void updateModeUi();
    void togglePreview(bool on);

    // Rich-text formatting (HTML mode).
    void mergeFormat(const QTextCharFormat &fmt);
    void toggleList(bool numbered);
    void insertLink();
    void clearFormatting();
    void syncFormatActions();

    ffi::Draft m_draft;
    ffi::BodyFormat m_format = ffi::BodyFormat::Plain;
    QComboBox *m_from = nullptr;
    QLineEdit *m_to = nullptr;
    QLineEdit *m_cc = nullptr;
    QLineEdit *m_bcc = nullptr;
    QLineEdit *m_subject = nullptr;
    QComboBox *m_formatBox = nullptr;
    QStackedWidget *m_editors = nullptr;
    QPlainTextEdit *m_text = nullptr; // plain text and Markdown
    QTextEdit *m_rich = nullptr;      // HTML
    QTextBrowser *m_preview = nullptr;
    QToolBar *m_richBar = nullptr;
    QToolBar *m_markdownBar = nullptr;
    QAction *m_previewAct = nullptr;
    QAction *m_boldAct = nullptr;
    QAction *m_italicAct = nullptr;
    QAction *m_underlineAct = nullptr;
    QAction *m_strikeAct = nullptr;
    QListWidget *m_attachments = nullptr;
    QCheckBox *m_sign = nullptr;
    QCheckBox *m_encrypt = nullptr;
    // OpenPGP or S/MIME; only shown if the account has both.
    QComboBox *m_method = nullptr;
    QAction *m_methodAction = nullptr;
    QTimer *m_keyCheck = nullptr;   // debounces recipient key checks
    bool m_encryptTouched = false;  // the user toggled Encrypt: leave it alone
    bool m_signTouched = false;     // same for Sign
    // Autocrypt is on: Encrypt also turns Sign on.
    bool m_autocrypt = false;
    bool m_signByAutocrypt = false;
    void followEncrypt();
    // Recipients who may be unable to read an encrypted message.
    QStringList m_unsure;
    bool smime() const;
    // Show what the account can do; `smime`: the method to select if it has both.
    void setAccountKeys(bool smime);
    // The account or the method changed.
    void updateKeySettings();
    QString m_initialBody;
    // For modified(): the fields and body as opened or last saved.
    QStringList m_savedFields;
    QString m_savedBody;
    // Same, at the moment a save was requested (typing may go on meanwhile).
    QStringList m_savingFields;
    QString m_savingBody;
    QStringList fields() const;
    QTimer *m_autosave = nullptr;
    QLabel *m_saveState = nullptr;
    // It says "Draft saved", which is true until the next change.
    bool m_showsSaved = false;
    bool m_done = false;          // sent, saved or discarded: just close
    bool m_closeWhenSaved = false;
    quint64 m_pending = 0; // request id while the core builds the message
};

} // namespace tern
