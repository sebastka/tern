#include "sievewindow.h"

#include <QAction>
#include <QCloseEvent>
#include <QComboBox>
#include <QFontDatabase>
#include <QHBoxLayout>
#include <QInputDialog>
#include <QLabel>
#include <QListWidget>
#include <QMessageBox>
#include <QPlainTextEdit>
#include <QPushButton>
#include <QSplitter>
#include <QTextBlock>
#include <QVBoxLayout>

#include <utility>

namespace tern {

SieveHighlighter::SieveHighlighter(QTextDocument *document, const QPalette &palette) : QSyntaxHighlighter(document)
{
    // The colors of "View Source".
    const bool dark = palette.color(QPalette::Base).lightness() < 128;
    m_command.setFontWeight(QFont::Bold);
    m_command.setForeground(dark ? QColor(0x7c, 0xb7, 0xff) : QColor(0x1d, 0x5f, 0xa8));
    m_tag.setForeground(dark ? QColor(0xff, 0xb8, 0x6c) : QColor(0xb3, 0x59, 0x00));
    m_string.setForeground(dark ? QColor(0x8f, 0xd1, 0x8f) : QColor(0x2e, 0x7d, 0x32));
    m_comment.setForeground(palette.color(QPalette::PlaceholderText));
}

void SieveHighlighter::highlightBlock(const QString &text)
{
    enum State { Code = 0, InString = 1, InComment = 2 };
    int state = qMax(0, previousBlockState());
    const int size = static_cast<int>(text.size());
    int i = 0;
    while (i < size) {
        const int start = i;
        if (state == InString) {
            while (i < size && text[i] != u'"')
                i += text[i] == u'\\' ? 2 : 1;
            if (i < size) {
                ++i;
                state = Code;
            }
            i = qMin(i, size);
            setFormat(start, i - start, m_string);
        } else if (state == InComment) {
            const qsizetype end = text.indexOf(u"*/", i);
            i = end < 0 ? size : static_cast<int>(end) + 2;
            if (end >= 0)
                state = Code;
            setFormat(start, i - start, m_comment);
        } else if (text[i] == u'#') {
            setFormat(i, size - i, m_comment);
            break;
        } else if (text[i] == u'"') {
            setFormat(i++, 1, m_string);
            state = InString;
        } else if (text[i] == u'/' && i + 1 < size && text[i + 1] == u'*') {
            setFormat(i, 2, m_comment);
            i += 2;
            state = InComment;
        } else if (text[i].isLetter() || text[i] == u'_' || text[i] == u':') {
            ++i;
            while (i < size && (text[i].isLetterOrNumber() || text[i] == u'_'))
                ++i;
            setFormat(start, i - start, text[start] == u':' ? m_tag : m_command);
        } else {
            ++i;
        }
    }
    setCurrentBlockState(state);
}

SieveWindow::SieveWindow(const QList<std::pair<QString, QString>> &accounts, const QString &current)
{
    setAttribute(Qt::WA_DeleteOnClose);
    setWindowTitle(tr("Server Filters"));
    resize(900, 600);

    m_accounts = new QComboBox(this);
    for (const auto &[id, name] : accounts) {
        m_accounts->addItem(name, id);
        if (id == current)
            m_accounts->setCurrentIndex(m_accounts->count() - 1);
    }
    m_account = m_accounts->currentIndex();
    m_accounts->setVisible(accounts.size() > 1);
    connect(m_accounts, &QComboBox::activated, this, [this](int index) {
        if (index == m_account)
            return;
        if (m_request != 0 || !mayLeave()) {
            m_accounts->setCurrentIndex(m_account);
            return;
        }
        m_account = index;
        closeScript();
        m_list->clear();
        m_names.clear();
        m_active.clear();
        request(Kind::List, {});
    });

    m_list = new QListWidget(this);
    connect(m_list, &QListWidget::currentItemChanged, this, [this](QListWidgetItem *item) {
        const QString name = item ? item->data(Qt::UserRole).toString() : QString();
        if (name.isEmpty() || name == m_name)
            return;
        if (m_request == 0 && mayLeave()) {
            closeScript();
            request(Kind::Open, name);
            return;
        }
        // Back to the open one, once the view is done with this change.
        QMetaObject::invokeMethod(this, [this] { selectOpenScript(); }, Qt::QueuedConnection);
    });
    m_new = new QPushButton(QIcon::fromTheme(QStringLiteral("list-add")), tr("New…"), this);
    connect(m_new, &QPushButton::clicked, this, &SieveWindow::newScript);
    m_delete = new QPushButton(QIcon::fromTheme(QStringLiteral("edit-delete")), tr("Delete"), this);
    connect(m_delete, &QPushButton::clicked, this, &SieveWindow::deleteScript);

    m_text = new QPlainTextEdit(this);
    m_text->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
    m_text->setLineWrapMode(QPlainTextEdit::NoWrap);
    m_text->setTabStopDistance(4 * m_text->fontMetrics().horizontalAdvance(u' '));
    new SieveHighlighter(m_text->document(), m_text->palette());
    connect(m_text->document(), &QTextDocument::modificationChanged, this, &SieveWindow::updateButtons);

    m_activate = new QPushButton(this);
    connect(m_activate, &QPushButton::clicked, this, &SieveWindow::toggleActive);
    m_check = new QPushButton(QIcon::fromTheme(QStringLiteral("tools-check-spelling")), tr("Check"), this);
    m_check->setToolTip(tr("Let the server look for errors, without saving"));
    connect(m_check, &QPushButton::clicked, this, [this] { request(Kind::Check, m_name); });
    m_save = new QPushButton(QIcon::fromTheme(QStringLiteral("document-save")), tr("Save"), this);
    connect(m_save, &QPushButton::clicked, this, &SieveWindow::save);

    m_message = new QLabel(this);
    m_message->setWordWrap(true);
    m_message->setTextFormat(Qt::PlainText);
    m_message->setTextInteractionFlags(Qt::TextSelectableByMouse);

    auto *left = new QWidget(this);
    auto *leftLayout = new QVBoxLayout(left);
    leftLayout->setContentsMargins({});
    leftLayout->addWidget(m_accounts);
    leftLayout->addWidget(m_list, 1);
    auto *listButtons = new QHBoxLayout;
    listButtons->addWidget(m_new);
    listButtons->addWidget(m_delete);
    leftLayout->addLayout(listButtons);

    auto *right = new QWidget(this);
    auto *rightLayout = new QVBoxLayout(right);
    rightLayout->setContentsMargins({});
    rightLayout->addWidget(m_text, 1);
    rightLayout->addWidget(m_message);
    auto *buttons = new QHBoxLayout;
    buttons->addWidget(m_activate);
    buttons->addStretch(1);
    buttons->addWidget(m_check);
    buttons->addWidget(m_save);
    rightLayout->addLayout(buttons);

    auto *splitter = new QSplitter(this);
    splitter->addWidget(left);
    splitter->addWidget(right);
    splitter->setStretchFactor(1, 1);
    splitter->setSizes({240, 660});
    auto *layout = new QVBoxLayout(this);
    layout->addWidget(splitter);

    auto *saveKey = new QAction(this);
    saveKey->setShortcut(QKeySequence::Save);
    connect(saveKey, &QAction::triggered, this, [this] {
        if (m_save->isEnabled())
            save();
    });
    addAction(saveKey);
    auto *closeKey = new QAction(this);
    closeKey->setShortcut(QKeySequence(QKeySequence::Close));
    connect(closeKey, &QAction::triggered, this, &QWidget::close);
    addAction(closeKey);

    connect(bridge(), &EventBridge::sieveReply, this, &SieveWindow::replied);
    request(Kind::List, {});
}

void SieveWindow::closeEvent(QCloseEvent *event)
{
    if (mayLeave())
        event->accept();
    else
        event->ignore();
}

void SieveWindow::request(Kind kind, const QString &name, bool overwrite)
{
    if (m_request != 0)
        return;
    m_kind = kind;
    m_requestName = name;
    m_requestScript = m_text->toPlainText();
    ffi::SieveAction a{};
    a.kind = kind;
    a.name = rs(name);
    a.script = rs(m_requestScript);
    a.is_new = m_isNew;
    a.original = rs(m_original);
    a.overwrite = overwrite;
    m_request = core().sieve(rs(m_accounts->itemData(m_account).toString()), std::move(a));
    showMessage(tr("Waiting for the server…"), false);
    updateButtons();
}

void SieveWindow::replied(const std::shared_ptr<ffi::SieveReply> &reply)
{
    if (reply->request != m_request)
        return;
    m_request = 0;
    const QString message = qs(reply->message);
    if (reply->outcome != ffi::SieveOutcome::Failed)
        showScripts(*reply);

    switch (reply->outcome) {
    case ffi::SieveOutcome::Done:
        break;
    case ffi::SieveOutcome::Conflict:
        showMessage({}, false);
        updateButtons();
        if (QMessageBox::question(this, tr("Save Filter"),
                                  m_isNew ? tr("The server already has a filter named “%1”. Replace it?").arg(m_name)
                                          : tr("“%1” was changed or deleted on the server since you opened it. "
                                               "Save your version anyway?")
                                                .arg(m_name),
                                  QMessageBox::Save | QMessageBox::Cancel, QMessageBox::Cancel)
            == QMessageBox::Save)
            request(Kind::Save, m_name, true);
        return;
    default:
        showMessage(message, true);
        if (m_kind == Kind::Check || m_kind == Kind::Save)
            goToLine(static_cast<int>(reply->line));
        updateButtons();
        return;
    }

    switch (m_kind) {
    case Kind::Open:
        edit(m_requestName, qs(reply->script), false);
        showMessage({}, false);
        break;
    case Kind::Check:
        showMessage(message.isEmpty() ? tr("No errors found.") : message, false);
        break;
    case Kind::Save:
        m_isNew = false;
        m_original = m_requestScript;
        // Typed while the server was working: still unsaved.
        m_text->document()->setModified(m_text->toPlainText() != m_original);
        if (!message.isEmpty())
            showMessage(message, false);
        else if (m_active == m_name)
            showMessage(tr("Saved. The server uses it from now on."), false);
        else
            showMessage(tr("Saved, but not in use: activate it to filter new mail with it."), false);
        break;
    case Kind::Activate:
        showMessage(m_requestName.isEmpty() ? tr("No filter is in use now.")
                                            : tr("The server now filters new mail with “%1”.").arg(m_requestName),
                    false);
        break;
    case Kind::Delete:
        closeScript();
        showMessage(tr("Deleted “%1”.").arg(m_requestName), false);
        break;
    default:
        showMessage(m_names.isEmpty() ? tr("There are no filters on the server yet.") : QString(), false);
        if (!m_active.isEmpty() && m_name.isEmpty())
            request(Kind::Open, m_active);
        break;
    }
    selectOpenScript();
    updateButtons();
}

void SieveWindow::showScripts(const ffi::SieveReply &reply)
{
    m_names.clear();
    m_active.clear();
    const QSignalBlocker blocker(m_list);
    m_list->clear();
    auto add = [this](const QString &name, const QString &text, bool bold) {
        auto *item = new QListWidgetItem(text, m_list);
        item->setData(Qt::UserRole, name);
        QFont f = item->font();
        f.setBold(bold);
        item->setFont(f);
    };
    for (const auto &s : reply.scripts) {
        const QString name = qs(s.name);
        m_names << name;
        if (s.active)
            m_active = name;
        add(name, s.active ? tr("%1 (active)").arg(name) : name, s.active);
    }
    if (m_isNew && !m_names.contains(m_name))
        add(m_name, tr("%1 (not saved)").arg(m_name), false);
    QStringList extensions = qsl(reply.extensions);
    extensions.sort();
    m_text->setToolTip(extensions.isEmpty() ? QString()
                                            : tr("Extensions of this server (for “require”): %1")
                                                  .arg(extensions.join(QStringLiteral(", "))));
    selectOpenScript();
}

void SieveWindow::selectOpenScript()
{
    const QSignalBlocker blocker(m_list);
    for (int i = 0; i < m_list->count(); ++i) {
        if (!m_name.isEmpty() && m_list->item(i)->data(Qt::UserRole).toString() == m_name) {
            m_list->setCurrentRow(i);
            return;
        }
    }
    m_list->setCurrentItem(nullptr);
    m_list->clearSelection();
}

void SieveWindow::edit(const QString &name, const QString &script, bool isNew)
{
    m_name = name;
    m_isNew = isNew;
    m_original = script;
    m_text->setPlainText(script);
    m_text->document()->setModified(isNew);
}

void SieveWindow::closeScript()
{
    edit({}, {}, false);
    selectOpenScript();
    updateButtons();
}

void SieveWindow::newScript()
{
    if (!mayLeave())
        return;
    QString name = m_names.isEmpty() ? QStringLiteral("main") : QString();
    for (;;) {
        bool ok = false;
        name = QInputDialog::getText(this, tr("New Filter"), tr("Name:"), QLineEdit::Normal, name, &ok).trimmed();
        if (!ok || name.isEmpty())
            return;
        if (!m_names.contains(name))
            break;
        QMessageBox::information(this, tr("New Filter"), tr("There is a filter named “%1” already.").arg(name));
    }
    closeScript();
    edit(name,
         tr("# Runs on the server for every new message. The first matching rule wins.\n"
            "require [\"fileinto\"];\n\n"
            "if header :contains \"List-Id\" \"example.org\" {\n"
            "    fileinto \"Lists\";\n"
            "    stop;\n"
            "}\n"),
         true);
    auto *item = new QListWidgetItem(tr("%1 (not saved)").arg(name), m_list);
    item->setData(Qt::UserRole, name);
    selectOpenScript();
    showMessage({}, false);
    updateButtons();
    m_text->setFocus();
}

void SieveWindow::deleteScript()
{
    if (m_name.isEmpty()
        || QMessageBox::question(this, tr("Delete Filter"), tr("Delete “%1” from the server?").arg(m_name),
                                 QMessageBox::Discard | QMessageBox::Cancel, QMessageBox::Cancel)
               != QMessageBox::Discard)
        return;
    request(Kind::Delete, m_name);
}

void SieveWindow::toggleActive() { request(Kind::Activate, m_active == m_name ? QString() : m_name); }

void SieveWindow::save() { request(Kind::Save, m_name); }

bool SieveWindow::mayLeave()
{
    if (m_name.isEmpty() || !m_text->document()->isModified())
        return true;
    return QMessageBox::warning(this, tr("Server Filters"), tr("“%1” has unsaved changes. Discard them?").arg(m_name),
                                QMessageBox::Discard | QMessageBox::Cancel, QMessageBox::Cancel)
           == QMessageBox::Discard;
}

void SieveWindow::showMessage(const QString &text, bool error)
{
    m_message->setText(text);
    QPalette p = palette();
    if (error)
        p.setColor(QPalette::WindowText, p.color(QPalette::Base).lightness() < 128 ? QColor(0xff, 0x8a, 0x80)
                                                                                  : QColor(0xc0, 0x39, 0x2b));
    m_message->setPalette(p);
}

void SieveWindow::goToLine(int line)
{
    const QTextBlock block = m_text->document()->findBlockByNumber(line - 1);
    if (line <= 0 || !block.isValid())
        return;
    QTextCursor cursor(block);
    cursor.movePosition(QTextCursor::EndOfBlock, QTextCursor::KeepAnchor);
    m_text->setTextCursor(cursor);
    m_text->setFocus();
}

void SieveWindow::updateButtons()
{
    const bool idle = m_request == 0;
    const bool open = idle && !m_name.isEmpty();
    const bool active = !m_name.isEmpty() && m_active == m_name;
    m_text->setEnabled(!m_name.isEmpty());
    m_new->setEnabled(idle);
    m_check->setEnabled(open);
    m_save->setEnabled(open && m_text->document()->isModified());
    // Servers refuse to delete the active script.
    m_delete->setEnabled(open && !m_isNew && !active);
    m_delete->setToolTip(active ? tr("Deactivate it first") : QString());
    m_activate->setEnabled(open && !m_isNew);
    m_activate->setText(active ? tr("Deactivate") : tr("Activate"));
    setWindowModified(m_text->document()->isModified());
}

} // namespace tern
