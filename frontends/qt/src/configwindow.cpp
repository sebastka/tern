#include "configwindow.h"

#include "look.h"

#include <QAction>
#include <QDesktopServices>
#include <QDir>
#include <QEvent>
#include <QFileInfo>
#include <QFontDatabase>
#include <QHBoxLayout>
#include <QIcon>
#include <QLabel>
#include <QPlainTextEdit>
#include <QPushButton>
#include <QScrollBar>
#include <QTabWidget>
#include <QUrl>
#include <QVBoxLayout>

#include <algorithm>

namespace tern {

ConfigHighlighter::ConfigHighlighter(QTextDocument *document, const QPalette &palette) : QSyntaxHighlighter(document)
{
    m_comment.setForeground(look::faint(palette));
    m_table.setFontWeight(QFont::Bold);
    m_table.setForeground(look::ink(palette, look::Ink::Purple));
    m_key.setForeground(look::ink(palette, look::Ink::Blue));
    m_string.setForeground(look::ink(palette, look::Ink::Green));
    m_value.setForeground(look::ink(palette, look::Ink::Orange));
    m_error.setUnderlineStyle(QTextCharFormat::WaveUnderline);
    m_error.setUnderlineColor(look::ink(palette, look::Ink::Orange));
}

const QTextCharFormat &ConfigHighlighter::format(ffi::ConfigToken token) const
{
    switch (token) {
    case ffi::ConfigToken::Table:
        return m_table;
    case ffi::ConfigToken::Key:
        return m_key;
    case ffi::ConfigToken::String:
        return m_string;
    case ffi::ConfigToken::Value:
        return m_value;
    case ffi::ConfigToken::Error:
        return m_error;
    default:
        return m_comment;
    }
}

void ConfigHighlighter::highlightBlock(const QString &text)
{
    // A string can go over several lines.
    const auto begin = static_cast<qint64>(currentBlock().position());
    const qint64 end = begin + text.size();
    auto it = std::partition_point(m_spans.cbegin(), m_spans.cend(),
                                   [begin](const ffi::ConfigSpan &s) { return qint64(s.start) + s.len <= begin; });
    for (; it != m_spans.cend() && it->start < end; ++it) {
        const qint64 from = qMax<qint64>(it->start, begin);
        const qint64 to = qMin<qint64>(qint64(it->start) + it->len, end);
        setFormat(static_cast<int>(from - begin), static_cast<int>(to - from), format(it->token));
    }
}

ConfigPage::ConfigPage(QWidget *parent) : QWidget(parent)
{
    m_path = new QLabel(this);
    m_path->setTextFormat(Qt::PlainText);
    m_path->setTextInteractionFlags(Qt::TextSelectableByMouse);
    m_path->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
    m_open = new QPushButton(QIcon::fromTheme(QStringLiteral("document-edit")), tr("Open in Editor"), this);
    m_open->setToolTip(tr("Tern doesn't change its configuration itself. It notices when you save the file."));
    connect(m_open, &QPushButton::clicked, this, [this] { QDesktopServices::openUrl(QUrl::fromLocalFile(m_file)); });
    m_problems = new QLabel(this);
    m_problems->setTextFormat(Qt::PlainText);
    m_problems->setTextInteractionFlags(Qt::TextSelectableByMouse);
    m_problems->setWordWrap(true);
    m_text = new QPlainTextEdit(this);
    m_text->setReadOnly(true);
    m_text->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
    m_text->setLineWrapMode(QPlainTextEdit::NoWrap);
    m_text->setUndoRedoEnabled(false);
    m_highlighter = new ConfigHighlighter(m_text->document(), m_text->palette());

    auto *bar = new QHBoxLayout;
    bar->addWidget(m_path, 1);
    bar->addWidget(m_open);
    auto *layout = new QVBoxLayout(this);
    layout->addLayout(bar);
    layout->addWidget(m_problems);
    layout->addWidget(m_text, 1);
}

void ConfigPage::setFile(const ffi::ConfigFile &file)
{
    m_file = qs(file.path);
    const QString home = QDir::homePath() + u'/';
    m_path->setText(m_file.startsWith(home) ? QStringLiteral("~/") + m_file.mid(home.size()) : m_file);
    m_open->setEnabled(file.exists);
    m_text->setPlaceholderText(file.exists ? tr("Nothing is set here.")
                                           : tr("This file doesn't exist, so the defaults apply."));
    const QStringList problems = qsl(file.problems);
    m_problems->setText(QStringLiteral("⚠ ") + problems.join(QStringLiteral("\n⚠ ")));
    m_problems->setVisible(!problems.isEmpty());

    const QString text = qs(file.text);
    if (text == m_text->toPlainText())
        return;
    QList<ffi::ConfigSpan> spans;
    spans.reserve(static_cast<qsizetype>(file.spans.size()));
    for (const auto &s : file.spans)
        spans << s;
    m_highlighter->setSpans(std::move(spans));
    // Stay where the user is reading.
    const int x = m_text->horizontalScrollBar()->value();
    const int y = m_text->verticalScrollBar()->value();
    m_text->setPlainText(text);
    m_text->horizontalScrollBar()->setValue(x);
    m_text->verticalScrollBar()->setValue(y);
}

ConfigWindow::ConfigWindow(const QString &account, const QString &name) : m_account(account)
{
    setAttribute(Qt::WA_DeleteOnClose);
    // Tern ends with its main window, even if this one is open.
    setAttribute(Qt::WA_QuitOnClose, false);
    setWindowTitle(account.isEmpty() ? tr("Global Configuration")
                                     : tr("Configuration: %1").arg(name.isEmpty() ? account : name));
    resize(760, 620);

    m_tabs = new QTabWidget(this);
    m_tabs->setDocumentMode(true);
    m_tabs->setTabBarAutoHide(true);
    auto *layout = new QVBoxLayout(this);
    layout->setContentsMargins({});
    layout->addWidget(m_tabs);
    refresh();
    connect(bridge(), &EventBridge::configChanged, this, &ConfigWindow::refresh);

    auto *closeKey = new QAction(this);
    closeKey->setShortcuts(QList<QKeySequence>{QKeySequence(QKeySequence::Close), QKeySequence(Qt::Key_Escape)});
    connect(closeKey, &QAction::triggered, this, &QWidget::close);
    addAction(closeKey);
}

void ConfigWindow::changeEvent(QEvent *event)
{
    // Back from the editor, in case the change wasn't noticed.
    if (event->type() == QEvent::ActivationChange && isActiveWindow())
        refresh();
    QWidget::changeEvent(event);
}

void ConfigWindow::refresh()
{
    const auto files = core().config_files(rs(m_account));
    for (int i = 0; i < static_cast<int>(files.size()); ++i) {
        const ffi::ConfigFile &file = files[static_cast<std::size_t>(i)];
        if (i == m_tabs->count())
            m_tabs->addTab(new ConfigPage(m_tabs), QFileInfo(qs(file.path)).fileName());
        static_cast<ConfigPage *>(m_tabs->widget(i))->setFile(file);
        m_tabs->setTabIcon(i, file.problems.empty() ? QIcon() : QIcon::fromTheme(QStringLiteral("dialog-warning")));
    }
}

} // namespace tern
