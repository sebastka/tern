#include "composewindow.h"

#include <QAction>
#include <QApplication>
#include <QCheckBox>
#include <QCloseEvent>
#include <QComboBox>
#include <QFileDialog>
#include <QFileInfo>
#include <QFontDatabase>
#include <QFormLayout>
#include <QTextDocument>
#include <QFrame>
#include <QInputDialog>
#include <QLabel>
#include <QLineEdit>
#include <QListWidget>
#include <QMessageBox>
#include <QPlainTextEdit>
#include <QShortcut>
#include <QStackedWidget>
#include <QStandardPaths>
#include <QTextBrowser>
#include <QTextCharFormat>
#include <QTextEdit>
#include <QTextList>
#include <QTimer>
#include <QToolBar>
#include <QVBoxLayout>

namespace tern {

namespace {

int formatIndex(ffi::BodyFormat f)
{
    switch (f) {
    case ffi::BodyFormat::Markdown:
        return 1;
    case ffi::BodyFormat::Html:
        return 2;
    default:
        return 0;
    }
}

ffi::BodyFormat formatAt(int index)
{
    switch (index) {
    case 1:
        return ffi::BodyFormat::Markdown;
    case 2:
        return ffi::BodyFormat::Html;
    default:
        return ffi::BodyFormat::Plain;
    }
}

// Attachments that aren't files but come from the saved draft.
const QLatin1String heldAttachment("tern-attachment:");

bool hiddenInTray = false;

// Composers are hidden while they send or save.
bool anyWindowLeft()
{
    if (hiddenInTray)
        return true;
    for (const QWidget *w : QApplication::topLevelWidgets()) {
        const auto *c = qobject_cast<const ComposeWindow *>(w);
        if ((w->isVisible() && w->testAttribute(Qt::WA_QuitOnClose)) || (c && c->busy()))
            return true;
    }
    return false;
}

} // namespace

void setHiddenInTray(bool hidden) { hiddenInTray = hidden; }

bool isHiddenInTray() { return hiddenInTray; }

void quitIfNoWindow()
{
    if (!anyWindowLeft())
        QCoreApplication::quit();
}

void quitWithLastWindow()
{
    QApplication::setQuitOnLastWindowClosed(false);
    // Queued: the window that was closed may still count as visible.
    QObject::connect(qApp, &QGuiApplication::lastWindowClosed, qApp, &quitIfNoWindow, Qt::QueuedConnection);
}

ComposeWindow::ComposeWindow(const ffi::Draft &draft, QWidget *parent) : QWidget(parent, Qt::Window), m_draft(draft)
{
    setAttribute(Qt::WA_DeleteOnClose);
    resize(820, 700);

    // Main toolbar: send, attach, editor mode, signing and encryption.
    auto *toolbar = new QToolBar(this);
    toolbar->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    QAction *send = toolbar->addAction(QIcon::fromTheme(QStringLiteral("mail-send")), tr("Send"), this,
                                       &ComposeWindow::send);
    send->setShortcut(QKeySequence(Qt::CTRL | Qt::Key_Return));
    send->setToolTip(tr("Send (Ctrl+Return)"));
    QAction *save = toolbar->addAction(QIcon::fromTheme(QStringLiteral("document-save")), tr("Save Draft"), this,
                                       [this] { saveDraft(false); });
    save->setShortcut(QKeySequence::Save);
    save->setToolTip(tr("Save to the Drafts folder (Ctrl+S)"));
    toolbar->addAction(QIcon::fromTheme(QStringLiteral("mail-attachment")), tr("Attach…"), this,
                       &ComposeWindow::addAttachments);
    toolbar->addSeparator();
    toolbar->addWidget(new QLabel(tr("Format: "), toolbar));
    m_formatBox = new QComboBox(toolbar);
    m_formatBox->addItems({tr("Plain text"), tr("Markdown"), tr("HTML")});
    m_formatBox->setToolTip(tr("Editor mode. Switching converts the text."));
    toolbar->addWidget(m_formatBox);
    toolbar->addSeparator();
    m_sign = new QCheckBox(tr("Sign"), toolbar);
    m_encrypt = new QCheckBox(tr("Encrypt"), toolbar);
    m_method = new QComboBox(toolbar);
    m_method->addItems({tr("OpenPGP"), tr("S/MIME")});
    m_method->setToolTip(tr("What to sign and encrypt with"));
    toolbar->addWidget(m_sign);
    toolbar->addWidget(m_encrypt);
    m_methodAction = toolbar->addWidget(m_method);
    auto *spacer = new QWidget(toolbar);
    spacer->setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Preferred);
    toolbar->addWidget(spacer);
    m_saveState = new QLabel(toolbar);
    m_saveState->setForegroundRole(QPalette::PlaceholderText);
    m_saveState->setContentsMargins(0, 0, 8, 0);
    toolbar->addWidget(m_saveState);

    // Rich-text formatting (HTML mode only).
    m_richBar = new QToolBar(this);
    m_richBar->setIconSize(QSize(16, 16));
    auto fmtAction = [this](const QString &icon, const QString &text, const QKeySequence &key) {
        QAction *a = m_richBar->addAction(QIcon::fromTheme(icon), text);
        a->setCheckable(true);
        a->setShortcut(key);
        a->setToolTip(QStringLiteral("%1 (%2)").arg(text, key.toString(QKeySequence::NativeText)));
        return a;
    };
    m_boldAct = fmtAction(QStringLiteral("format-text-bold"), tr("Bold"), QKeySequence::Bold);
    m_italicAct = fmtAction(QStringLiteral("format-text-italic"), tr("Italic"), QKeySequence::Italic);
    m_underlineAct = fmtAction(QStringLiteral("format-text-underline"), tr("Underline"), QKeySequence::Underline);
    m_strikeAct = fmtAction(QStringLiteral("format-text-strikethrough"), tr("Strikethrough"), QKeySequence());
    connect(m_boldAct, &QAction::triggered, this, [this](bool on) {
        QTextCharFormat f;
        f.setFontWeight(on ? QFont::Bold : QFont::Normal);
        mergeFormat(f);
    });
    connect(m_italicAct, &QAction::triggered, this, [this](bool on) {
        QTextCharFormat f;
        f.setFontItalic(on);
        mergeFormat(f);
    });
    connect(m_underlineAct, &QAction::triggered, this, [this](bool on) {
        QTextCharFormat f;
        f.setFontUnderline(on);
        mergeFormat(f);
    });
    connect(m_strikeAct, &QAction::triggered, this, [this](bool on) {
        QTextCharFormat f;
        f.setFontStrikeOut(on);
        mergeFormat(f);
    });
    m_richBar->addSeparator();
    m_richBar->addAction(QIcon::fromTheme(QStringLiteral("format-list-unordered")), tr("Bulleted list"), this,
                         [this] { toggleList(false); });
    m_richBar->addAction(QIcon::fromTheme(QStringLiteral("format-list-ordered")), tr("Numbered list"), this,
                         [this] { toggleList(true); });
    m_richBar->addSeparator();
    QAction *link = m_richBar->addAction(QIcon::fromTheme(QStringLiteral("insert-link")), tr("Link…"), this,
                                         &ComposeWindow::insertLink);
    link->setShortcut(QKeySequence(Qt::CTRL | Qt::Key_K));
    m_richBar->addAction(QIcon::fromTheme(QStringLiteral("edit-clear-all")), tr("Clear formatting"), this,
                         &ComposeWindow::clearFormatting);
    // Icons when the theme has them all (Breeze does), text otherwise.
    bool allIcons = true;
    for (QAction *a : m_richBar->actions())
        allIcons &= a->isSeparator() || !a->icon().isNull();
    m_richBar->setToolButtonStyle(allIcons ? Qt::ToolButtonIconOnly : Qt::ToolButtonTextOnly);

    // Markdown: preview toggle.
    m_markdownBar = new QToolBar(this);
    m_previewAct = m_markdownBar->addAction(QIcon::fromTheme(QStringLiteral("document-preview")), tr("Preview"));
    m_previewAct->setCheckable(true);
    m_previewAct->setShortcut(QKeySequence(Qt::CTRL | Qt::SHIFT | Qt::Key_P));
    m_markdownBar->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    connect(m_previewAct, &QAction::toggled, this, &ComposeWindow::togglePreview);
    m_markdownBar->addWidget(new QLabel(tr("  CommonMark: **bold**, *italic*, [link](url), - lists, > quotes"),
                                        m_markdownBar));

    // Header fields.
    m_from = new QComboBox(this);
    m_from->setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Fixed);
    for (const auto &a : core().accounts())
        m_from->addItem(QStringLiteral("%1 <%2>").arg(qs(a.name), qs(a.email)), qs(a.id));
    const int current = m_from->findData(qs(draft.account));
    if (current >= 0)
        m_from->setCurrentIndex(current);
    // Replies and forwards keep the account of the original message.
    m_from->setEnabled(draft.reply_to_message.account.empty() && draft.forward_message.account.empty());

    m_to = new QLineEdit(qs(draft.to), this);
    m_cc = new QLineEdit(qs(draft.cc), this);
    m_bcc = new QLineEdit(qs(draft.bcc), this);
    m_subject = new QLineEdit(qs(draft.subject), this);
    for (QLineEdit *e : {m_to, m_cc, m_bcc})
        e->setPlaceholderText(tr("Name <address>, …"));

    auto *form = new QFormLayout;
    form->setHorizontalSpacing(10);
    form->setVerticalSpacing(6);
    form->setFieldGrowthPolicy(QFormLayout::AllNonFixedFieldsGrow);
    form->addRow(tr("From:"), m_from);
    form->addRow(tr("To:"), m_to);
    form->addRow(tr("Cc:"), m_cc);
    form->addRow(tr("Bcc:"), m_bcc);
    form->addRow(tr("Subject:"), m_subject);

    // Editors.
    m_text = new QPlainTextEdit(this);
    m_text->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
    m_text->setLineWrapMode(QPlainTextEdit::WidgetWidth);
    m_rich = new QTextEdit(this);
    m_rich->setAcceptRichText(true);
    m_rich->setAutoFormatting(QTextEdit::AutoBulletList);
    connect(m_rich, &QTextEdit::currentCharFormatChanged, this, &ComposeWindow::syncFormatActions);
    m_preview = new QTextBrowser(this);
    m_preview->setOpenLinks(false);
    m_editors = new QStackedWidget(this);
    m_editors->addWidget(m_text);
    m_editors->addWidget(m_rich);
    m_editors->addWidget(m_preview);
    // Edge to edge, with the text in line with the fields above.
    for (QFrame *e : {static_cast<QFrame *>(m_text), static_cast<QFrame *>(m_rich), static_cast<QFrame *>(m_preview)})
        e->setFrameShape(QFrame::NoFrame);
    for (QTextDocument *d : {m_text->document(), m_rich->document(), m_preview->document()})
        d->setDocumentMargin(12);

    m_attachments = new QListWidget(this);
    m_attachments->setMaximumHeight(80);
    m_attachments->setFlow(QListView::LeftToRight);
    m_attachments->setToolTip(tr("Press Delete to remove an attachment"));
    for (const auto &path : draft.attachments)
        addAttachment(qs(path));
    m_attachments->setVisible(m_attachments->count() > 0);
    auto *removeAttachment = new QShortcut(QKeySequence::Delete, m_attachments, nullptr, nullptr, Qt::WidgetShortcut);
    connect(removeAttachment, &QShortcut::activated, this, [this] {
        delete m_attachments->currentItem();
        m_attachments->setVisible(m_attachments->count() > 0);
        touched();
    });

    auto *layout = new QVBoxLayout(this);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    layout->addWidget(toolbar);
    auto *inner = new QVBoxLayout;
    inner->setContentsMargins(12, 8, 12, 6);
    inner->setSpacing(8);
    inner->addLayout(form);
    inner->addWidget(m_attachments);
    inner->addWidget(m_richBar);
    inner->addWidget(m_markdownBar);
    layout->addLayout(inner);
    auto *line = new QFrame(this);
    line->setFixedHeight(1);
    line->setAutoFillBackground(true);
    line->setBackgroundRole(QPalette::Mid);
    layout->addWidget(line);
    layout->addWidget(m_editors, 1);

    setBody(qs(draft.body), draft.format);
    m_initialBody = body();
    m_sign->setChecked(draft.sign);
    m_encrypt->setChecked(draft.encrypt);
    setAccountKeys(draft.smime);
    // activated() is user input only.
    connect(m_method, &QComboBox::activated, this, [this] {
        updateKeySettings();
        checkRecipientKeys();
        touched();
    });
    connect(m_formatBox, &QComboBox::currentIndexChanged, this, &ComposeWindow::formatSelected);
    connect(m_from, &QComboBox::currentIndexChanged, this, &ComposeWindow::accountChanged);

    // Encrypt follows the recipients' keys (debounced while typing) until
    // the user decides; clicked() is user input only, unlike toggled().
    m_keyCheck = new QTimer(this);
    m_keyCheck->setSingleShot(true);
    m_keyCheck->setInterval(400);
    connect(m_keyCheck, &QTimer::timeout, this, &ComposeWindow::checkRecipientKeys);
    for (QLineEdit *e : {m_to, m_cc, m_bcc})
        connect(e, &QLineEdit::textChanged, m_keyCheck, qOverload<>(&QTimer::start));
    connect(m_encrypt, &QCheckBox::clicked, this, [this] {
        m_encryptTouched = true;
        checkRecipientKeys();
        touched();
    });
    connect(m_encrypt, &QCheckBox::toggled, this, &ComposeWindow::followEncrypt);
    connect(m_sign, &QCheckBox::clicked, this, [this] {
        m_signTouched = true;
        touched();
    });
    if (draftMessage().valid() || draft.recovered)
        m_signTouched = true;
    // A draft saved with Encrypt on: never turned off without the user, not
    // even when a key is missing now.
    if (draft.encrypt && (draftMessage().valid() || draft.recovered))
        m_encryptTouched = true;
    checkRecipientKeys();

    const QString subject = m_subject->text();
    setWindowTitle(subject.isEmpty() ? tr("New Message") : subject);
    connect(m_subject, &QLineEdit::textChanged, this,
            [this](const QString &t) { setWindowTitle(t.isEmpty() ? tr("New Message") : t); });

    // Autosave: a few seconds after the first change, so continuous typing
    // is saved too.
    m_autosave = new QTimer(this);
    m_autosave->setSingleShot(true);
    m_autosave->setInterval(3000);
    connect(m_autosave, &QTimer::timeout, this, [this] {
        if (m_pending == 0 && modified())
            core().autosave_draft(currentDraft());
    });
    setUnmodified();
    if (draft.recovered) {
        // Exists only as an autosave: ask before closing.
        m_savedFields.clear();
        m_saveState->setText(tr("Restored"));
        m_saveState->setToolTip(tr("This message was not saved or sent when Tern last closed, "
                                   "or the server refused to store it."));
        touched();
    }
    for (QLineEdit *e : {m_to, m_cc, m_bcc, m_subject})
        connect(e, &QLineEdit::textChanged, this, &ComposeWindow::touched);
    connect(m_text, &QPlainTextEdit::textChanged, this, &ComposeWindow::touched);
    connect(m_rich, &QTextEdit::textChanged, this, &ComposeWindow::touched);

    connect(bridge(), &EventBridge::draftSaved, this, [this](quint64 request, const QString &error, const Key &message) {
        if (request != m_pending)
            return;
        m_pending = 0;
        draftSaved(error, message);
    });
    connect(bridge(), &EventBridge::draftQueued, this, [this](quint64 request, const QString &error) {
        if (request != m_pending)
            return;
        m_pending = 0;
        if (error.isEmpty()) {
            finish();
            // The message is in the outbox: let it go out before quitting (if
            // it can't, it is sent at the next start).
            if (!anyWindowLeft()) {
                connect(bridge(), &EventBridge::sendResult, qApp, &quitIfNoWindow, Qt::QueuedConnection);
                QTimer::singleShot(30000, qApp, &quitIfNoWindow);
            }
            return;
        }
        show();
        raise();
        activateWindow();
        touched();
        QMessageBox::warning(this, tr("Message Not Sent"), literal(error));
    });

    if (m_to->text().isEmpty()) {
        m_to->setFocus();
    } else if (m_format == ffi::BodyFormat::Html) {
        m_rich->setFocus();
        m_rich->moveCursor(QTextCursor::Start);
    } else {
        m_text->setFocus();
        m_text->moveCursor(QTextCursor::Start);
    }
}

// ---------------------------------------------------------- editor modes

QString ComposeWindow::body() const
{
    return m_format == ffi::BodyFormat::Html ? m_rich->toHtml() : m_text->toPlainText();
}

void ComposeWindow::setBody(const QString &body, ffi::BodyFormat format)
{
    m_format = format;
    if (format == ffi::BodyFormat::Html)
        m_rich->setHtml(body);
    else
        m_text->setPlainText(body);
    {
        QSignalBlocker block(m_formatBox);
        m_formatBox->setCurrentIndex(formatIndex(format));
    }
    m_previewAct->setChecked(false);
    updateModeUi();
}

void ComposeWindow::formatSelected(int index)
{
    const ffi::BodyFormat to = formatAt(index);
    if (to == m_format)
        return;
    if (m_format == ffi::BodyFormat::Html && to == ffi::BodyFormat::Plain
        && QMessageBox::question(this, tr("Switch to Plain Text"),
                                 tr("Switching to plain text removes all formatting. Continue?"))
               != QMessageBox::Yes) {
        QSignalBlocker block(m_formatBox);
        m_formatBox->setCurrentIndex(formatIndex(m_format));
        return;
    }
    const bool wasModified = bodyModified();
    const bool wasSaved = !modified();
    const QString converted = qs(core().convert_body(rs(body()), m_format, to));
    setBody(converted, to);
    // A pure mode switch isn't an edit.
    if (!wasModified)
        m_initialBody = body();
    if (wasSaved)
        setUnmodified();
    (to == ffi::BodyFormat::Html ? static_cast<QWidget *>(m_rich) : m_text)->setFocus();
}

void ComposeWindow::updateModeUi()
{
    const bool html = m_format == ffi::BodyFormat::Html;
    m_richBar->setVisible(html);
    m_markdownBar->setVisible(m_format == ffi::BodyFormat::Markdown);
    m_editors->setCurrentWidget(html ? static_cast<QWidget *>(m_rich) : m_text);
}

void ComposeWindow::togglePreview(bool on)
{
    if (on && m_format == ffi::BodyFormat::Markdown) {
        m_preview->setHtml(qs(core().markdown_preview(rs(m_text->toPlainText()))));
        m_editors->setCurrentWidget(m_preview);
    } else {
        updateModeUi();
        m_text->setFocus();
    }
}

// ------------------------------------------------------- rich formatting

void ComposeWindow::mergeFormat(const QTextCharFormat &fmt)
{
    QTextCursor cursor = m_rich->textCursor();
    if (!cursor.hasSelection())
        cursor.select(QTextCursor::WordUnderCursor);
    cursor.mergeCharFormat(fmt);
    m_rich->mergeCurrentCharFormat(fmt);
    m_rich->setFocus();
}

void ComposeWindow::toggleList(bool numbered)
{
    QTextCursor cursor = m_rich->textCursor();
    const auto style = numbered ? QTextListFormat::ListDecimal : QTextListFormat::ListDisc;
    if (QTextList *list = cursor.currentList(); list && list->format().style() == style) {
        // Already this kind of list: turn the block back into a paragraph.
        list->remove(cursor.block());
        QTextBlockFormat bf = cursor.blockFormat();
        bf.setIndent(0);
        cursor.setBlockFormat(bf);
    } else {
        cursor.createList(style);
    }
    m_rich->setFocus();
}

void ComposeWindow::insertLink()
{
    QTextCursor cursor = m_rich->textCursor();
    bool ok = false;
    const QString url = QInputDialog::getText(this, tr("Insert Link"), tr("Address:"), QLineEdit::Normal,
                                              QStringLiteral("https://"), &ok)
                            .trimmed();
    if (!ok || url.isEmpty() || url == u"https://")
        return;
    QTextCharFormat f;
    f.setAnchor(true);
    f.setAnchorHref(url);
    f.setFontUnderline(true);
    f.setForeground(palette().link());
    if (cursor.hasSelection())
        cursor.mergeCharFormat(f);
    else
        cursor.insertText(url, f);
    m_rich->setFocus();
}

void ComposeWindow::clearFormatting()
{
    QTextCursor cursor = m_rich->textCursor();
    if (cursor.hasSelection())
        cursor.setCharFormat(QTextCharFormat());
    m_rich->setCurrentCharFormat(QTextCharFormat());
    syncFormatActions();
}

void ComposeWindow::syncFormatActions()
{
    const QTextCharFormat f = m_rich->currentCharFormat();
    m_boldAct->setChecked(f.fontWeight() >= QFont::Bold);
    m_italicAct->setChecked(f.fontItalic());
    m_underlineAct->setChecked(f.fontUnderline());
    m_strikeAct->setChecked(f.fontStrikeOut());
}

// ---------------------------------------------------------------- the rest

void ComposeWindow::accountChanged()
{
    const QString id = m_from->currentData().toString();
    setAccountKeys(smime());
    // An untouched new message follows the account: its signature, editor
    // mode, method and signing defaults. Edited text is never replaced.
    bool untouched = false;
    if (!bodyModified() && !draftMessage().valid() && !m_draft.recovered) {
        const QStringList now = fields();
        // All but the account, which just changed.
        untouched = now.mid(1) == m_savedFields.mid(1);
        const ffi::Draft fresh = core().new_draft(rs(id));
        setBody(qs(fresh.body), fresh.format);
        m_initialBody = body();
        setAccountKeys(fresh.smime);
        m_sign->setChecked(fresh.sign && m_sign->isEnabled());
    } else if (!m_sign->isEnabled()) {
        m_sign->setChecked(false);
    }
    // The new account may want encryption differently.
    checkRecipientKeys();
    if (untouched)
        setUnmodified();
    else
        touched();
}

bool ComposeWindow::smime() const
{
    return m_method->currentIndex() == 1;
}

void ComposeWindow::setAccountKeys(bool smime)
{
    const QString id = m_from->currentData().toString();
    for (const auto &a : core().accounts()) {
        if (qs(a.id) != id)
            continue;
        const bool both = a.has_pgp_key && a.has_smime_key;
        // A reply to encrypted mail keeps its method even without a key of
        // the account's own.
        if (!both && !m_draft.encryption_required)
            smime = a.has_smime_key;
        m_methodAction->setVisible(both);
    }
    m_method->setCurrentIndex(smime ? 1 : 0);
    updateKeySettings();
}

void ComposeWindow::updateKeySettings()
{
    const QString id = m_from->currentData().toString();
    for (const auto &a : core().accounts()) {
        if (qs(a.id) != id)
            continue;
        const bool hasKey = smime() ? a.has_smime_key : a.has_pgp_key;
        m_sign->setEnabled(hasKey);
        m_sign->setToolTip(hasKey    ? QString()
                           : smime() ? tr("No S/MIME certificate configured for this account")
                                     : tr("No PGP key configured for this account"));
        m_autocrypt = a.autocrypt && !smime();
    }
}

void ComposeWindow::followEncrypt()
{
    // Autocrypt wants encrypted mail to be signed. The user can still turn
    // it off.
    if (m_signTouched)
        return;
    if (m_encrypt->isChecked() && m_autocrypt && m_sign->isEnabled() && !m_sign->isChecked()) {
        m_sign->setChecked(true);
        m_signByAutocrypt = true;
    } else if (!m_encrypt->isChecked() && m_signByAutocrypt) {
        m_sign->setChecked(false);
        m_signByAutocrypt = false;
    }
}

void ComposeWindow::checkRecipientKeys()
{
    const ffi::RecipientKeys keys =
        core().recipient_keys(rs(m_from->currentData().toString()), smime(), rs(m_to->text()), rs(m_cc->text()),
                              rs(m_bcc->text()));
    // Half-typed addresses: decide once they parse.
    if (!keys.valid)
        return;
    const QStringList missing = qsl(keys.missing);
    // Their answer to encrypted mail is worth the risk.
    m_unsure = m_draft.encryption_required ? QStringList() : qsl(keys.unsure);
    const bool allHaveKeys = keys.recipients > 0 && missing.isEmpty();
    // Until the user decides: replies to encrypted mail stay encrypted, and
    // for others the configuration and the recipients' wishes count.
    if (!m_encryptTouched && m_draft.encryption_required)
        m_encrypt->setChecked(true);
    else if (!m_encryptTouched)
        m_encrypt->setChecked(keys.encrypt);

    QString tip;
    if (keys.recipients == 0)
        tip = smime() ? tr("Encrypt with the recipients' S/MIME certificates")
                      : tr("Encrypt with the recipients' OpenPGP keys");
    else if (allHaveKeys)
        tip = smime() ? tr("Every recipient has a valid certificate in your keyring")
        : m_autocrypt ? tr("There is a key for every recipient")
                      : tr("Every recipient has a key in your keyring");
    else if (smime())
        tip = tr("No valid certificate in your keyring for:\n%1").arg(missing.join(u'\n'));
    else
        tip = (m_autocrypt ? tr("No key known for:\n%1") : tr("No key in your keyring for:\n%1"))
                  .arg(missing.join(u'\n'));
    if (!m_unsure.isEmpty())
        tip += QStringLiteral("\n\n") + tr("May be unable to read it (old or second-hand key):\n%1").arg(m_unsure.join(u'\n'));
    if (m_draft.encryption_required)
        tip += QStringLiteral("\n\n") + tr("This replies to or forwards encrypted mail: sending it unencrypted exposes the quoted text.");
    else if (m_encrypt->isChecked() && !missing.isEmpty())
        tip += QStringLiteral("\n\n") + (smime() ? tr("Sending will fail. A signed message from them brings their certificate.") : tr("Sending will look for these keys (WKD, if enabled) and fail if one is missing."));
    m_encrypt->setToolTip(literal(tip));
    // Make a missing key visible without hovering.
    m_encrypt->setIcon(m_encrypt->isChecked() && (!missing.isEmpty() || !m_unsure.isEmpty())
                           ? QIcon::fromTheme(QStringLiteral("dialog-warning"))
                           : QIcon());
}

void ComposeWindow::addAttachments()
{
    const QStringList files = QFileDialog::getOpenFileNames(
        this, tr("Attach Files"), QStandardPaths::writableLocation(QStandardPaths::HomeLocation));
    for (const QString &f : files)
        addAttachment(f);
    m_attachments->setVisible(m_attachments->count() > 0);
    if (!files.isEmpty())
        touched();
}

void ComposeWindow::addAttachment(const QString &path)
{
    // The item's data is what the core gets; held attachments show their name.
    const QString shown = path.startsWith(heldAttachment) ? path.mid(path.indexOf(u'/') + 1) : path;
    auto *item = new QListWidgetItem(shown, m_attachments);
    item->setData(Qt::UserRole, path);
}

// ----------------------------------------------------------------- drafts

QStringList ComposeWindow::fields() const
{
    QStringList f{m_from->currentData().toString(),
                  m_to->text(),
                  m_cc->text(),
                  m_bcc->text(),
                  m_subject->text(),
                  m_sign->isChecked() ? QStringLiteral("sign") : QString(),
                  m_encrypt->isChecked() ? QStringLiteral("encrypt") : QString(),
                  smime() ? QStringLiteral("smime") : QString()};
    for (int i = 0; i < m_attachments->count(); ++i)
        f << m_attachments->item(i)->data(Qt::UserRole).toString();
    return f;
}

bool ComposeWindow::modified() const
{
    return !m_done && (fields() != m_savedFields || body() != m_savedBody);
}

void ComposeWindow::setUnmodified()
{
    m_savedFields = fields();
    m_savedBody = body();
}

void ComposeWindow::touched()
{
    if (m_showsSaved && modified()) {
        m_showsSaved = false;
        m_saveState->clear();
    }
    if (m_autosave && !m_autosave->isActive() && !m_done)
        m_autosave->start();
}

ffi::Draft ComposeWindow::currentDraft() const
{
    ffi::Draft d = m_draft;
    d.account = rs(m_from->currentData().toString());
    d.to = rs(m_to->text());
    d.cc = rs(m_cc->text());
    d.bcc = rs(m_bcc->text());
    d.subject = rs(m_subject->text());
    d.body = rs(body());
    d.format = m_format;
    d.smime = smime();
    d.sign = m_sign->isChecked();
    d.encrypt = m_encrypt->isChecked();
    d.attachments.clear();
    for (int i = 0; i < m_attachments->count(); ++i)
        d.attachments.push_back(rs(m_attachments->item(i)->data(Qt::UserRole).toString()));
    return d;
}

void ComposeWindow::finish()
{
    m_done = true;
    close();
}

void ComposeWindow::saveDraft(bool thenClose)
{
    if (m_pending != 0)
        return;
    m_closeWhenSaved = thenClose;
    m_savingFields = fields();
    m_savingBody = body();
    m_pending = core().save_draft(currentDraft());
    m_showsSaved = false;
    m_saveState->setText(tr("Saving…"));
    m_saveState->setToolTip({});
    // As when sending: come back if it fails.
    if (thenClose)
        hide();
}

void ComposeWindow::draftSaved(const QString &error, const Key &message)
{
    if (!error.isEmpty()) {
        m_closeWhenSaved = false;
        m_saveState->setText(tr("Not saved"));
        show();
        raise();
        activateWindow();
        touched();
        QMessageBox::warning(this, tr("Draft Not Saved"), literal(error));
        return;
    }
    // The next save replaces this version.
    m_draft.draft_message = message.toFfi();
    m_draft.recovered = false;
    m_savedFields = m_savingFields;
    m_savedBody = m_savingBody;
    m_showsSaved = true;
    m_saveState->setText(tr("Draft saved"));
    // Typed while it was being saved?
    const bool more = modified();
    if (m_closeWhenSaved && more) {
        saveDraft(true);
    } else if (m_closeWhenSaved) {
        finish();
        quitIfNoWindow();
    } else if (more) {
        touched();
    }
}

void ComposeWindow::send()
{
    if (m_pending != 0)
        return;
    if (m_to->text().trimmed().isEmpty() && m_cc->text().trimmed().isEmpty() && m_bcc->text().trimmed().isEmpty()) {
        QMessageBox::warning(this, tr("Send"), tr("Please enter at least one recipient."));
        m_to->setFocus();
        return;
    }
    if (m_subject->text().trimmed().isEmpty()
        && QMessageBox::question(this, tr("Send"), tr("Send this message without a subject?")) != QMessageBox::Yes)
        return;

    // Addresses typed just now.
    if (m_keyCheck->isActive()) {
        m_keyCheck->stop();
        checkRecipientKeys();
    }
    if (m_encrypt->isChecked() && !m_unsure.isEmpty()
        && QMessageBox::question(this, tr("Send"),
                                 literal(tr("Send this message encrypted? These recipients may be unable to read it, because "
                                    "the key Tern knows is old or came from somebody else:\n\n%1")
                                     .arg(m_unsure.join(u'\n'))))
               != QMessageBox::Yes)
        return;

    // Building (and gpg, which may ask for a passphrase) runs in the core.
    // Hide meanwhile; come back if the message can't be built.
    m_pending = core().send(currentDraft());
    hide();
}

void ComposeWindow::closeEvent(QCloseEvent *event)
{
    if (m_pending != 0) {
        // Being sent or saved: closes itself once that worked.
        event->ignore();
        m_closeWhenSaved = true;
        return;
    }
    if (modified()) {
        const auto answer = QMessageBox::question(
            this, tr("Save Draft"),
            draftMessage().valid() ? tr("Save the changes to this draft?") : tr("Save this message as a draft?"),
            QMessageBox::Save | QMessageBox::Discard | QMessageBox::Cancel, QMessageBox::Save);
        if (answer != QMessageBox::Discard) {
            event->ignore();
            if (answer == QMessageBox::Save)
                saveDraft(true);
            return;
        }
    }
    m_done = true;
    m_autosave->stop();
    core().close_draft(m_draft.id);
    event->accept();
}

} // namespace tern
