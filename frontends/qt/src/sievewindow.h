// "Server Filters": the Sieve scripts on an account's mail server. All work
// is done by the core; this is a list and an editor.
#pragma once

#include "core.h"

#include <QSyntaxHighlighter>
#include <QWidget>

class QCloseEvent;
class QComboBox;
class QLabel;
class QListWidget;
class QPlainTextEdit;
class QPushButton;

namespace tern {

class SieveHighlighter : public QSyntaxHighlighter {
    Q_OBJECT
public:
    SieveHighlighter(QTextDocument *document, const QPalette &palette);

protected:
    void highlightBlock(const QString &text) override;

private:
    QTextCharFormat m_command;
    QTextCharFormat m_tag;
    QTextCharFormat m_string;
    QTextCharFormat m_comment;
};

class SieveWindow : public QWidget {
    Q_OBJECT
public:
    // Accounts with `[sieve]`: id and name. Starts with `current`, if it is
    // one of them.
    SieveWindow(const QList<std::pair<QString, QString>> &accounts, const QString &current);

protected:
    void closeEvent(QCloseEvent *event) override;

private:
    using Kind = ffi::SieveActionKind;

    void request(Kind kind, const QString &name, bool overwrite = false);
    void replied(const std::shared_ptr<ffi::SieveReply> &reply);
    void showScripts(const ffi::SieveReply &reply);
    // Put a script in the editor. A new one isn't on the server yet.
    void edit(const QString &name, const QString &script, bool isNew);
    void closeScript();
    void selectOpenScript();
    void newScript();
    void deleteScript();
    void toggleActive();
    void save();
    // Saved, or the user doesn't mind losing the changes.
    bool mayLeave();
    void showMessage(const QString &text, bool error);
    void goToLine(int line);
    void updateButtons();

    QComboBox *m_accounts = nullptr;
    int m_account = 0;
    QListWidget *m_list = nullptr;
    QPlainTextEdit *m_text = nullptr;
    QLabel *m_message = nullptr;
    QPushButton *m_new = nullptr;
    QPushButton *m_delete = nullptr;
    QPushButton *m_activate = nullptr;
    QPushButton *m_check = nullptr;
    QPushButton *m_save = nullptr;

    // The script in the editor; empty name: none.
    QString m_name;
    bool m_isNew = false;
    QString m_original;
    QString m_active;
    QStringList m_names;

    // One request at a time: its id, and what it is.
    quint64 m_request = 0;
    Kind m_kind = Kind::List;
    QString m_requestName;
    QString m_requestScript;
};

} // namespace tern
