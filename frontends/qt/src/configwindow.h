// The config files, read-only: Tern never writes them (§5). Masking secrets
// and finding what to color is done by the core (tern-config).
#pragma once

#include "core.h"

#include <QList>
#include <QSyntaxHighlighter>
#include <QWidget>

class QLabel;
class QPlainTextEdit;
class QPushButton;
class QTabWidget;

namespace tern {

class ConfigHighlighter : public QSyntaxHighlighter {
    Q_OBJECT
public:
    ConfigHighlighter(QTextDocument *document, const QPalette &palette);
    // For the text set next.
    void setSpans(QList<ffi::ConfigSpan> spans) { m_spans = std::move(spans); }

protected:
    void highlightBlock(const QString &text) override;

private:
    const QTextCharFormat &format(ffi::ConfigToken token) const;

    QList<ffi::ConfigSpan> m_spans; // by position
    QTextCharFormat m_comment;
    QTextCharFormat m_table;
    QTextCharFormat m_key;
    QTextCharFormat m_string;
    QTextCharFormat m_value;
    QTextCharFormat m_error;
};

// One file.
class ConfigPage : public QWidget {
    Q_OBJECT
public:
    explicit ConfigPage(QWidget *parent = nullptr);
    void setFile(const ffi::ConfigFile &file);

private:
    QString m_file;
    QLabel *m_path = nullptr;
    QLabel *m_problems = nullptr;
    QPushButton *m_open = nullptr;
    QPlainTextEdit *m_text = nullptr;
    ConfigHighlighter *m_highlighter = nullptr;
};

// tern.toml and profile.toml, or the file of one account. Follows changes.
class ConfigWindow : public QWidget {
    Q_OBJECT
public:
    // Global if `account` is empty; `name` is for the title.
    ConfigWindow(const QString &account, const QString &name);
    QString account() const { return m_account; }

protected:
    void changeEvent(QEvent *event) override;

private:
    void refresh();

    QString m_account;
    QTabWidget *m_tabs = nullptr;
};

} // namespace tern
