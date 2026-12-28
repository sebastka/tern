// "Autocrypt": the key of an account, and moving it to another mail program.
#pragma once

#include "core.h"

#include <QDialog>

class QComboBox;
class QLabel;
class QPushButton;

namespace tern {

class AutocryptDialog : public QDialog {
    Q_OBJECT
public:
    // Accounts with `[autocrypt]`: id and name. Starts with `current`, if it
    // is one of them.
    AutocryptDialog(const QList<std::pair<QString, QString>> &accounts, const QString &current, QWidget *parent);

private:
    using Kind = ffi::AutocryptActionKind;
    void request(Kind kind);
    void replied(const std::shared_ptr<ffi::AutocryptReply> &reply);
    void sendSetup();
    void showCode(const QString &code);

    QComboBox *m_accounts = nullptr;
    QLabel *m_state = nullptr;
    QPushButton *m_create = nullptr;
    QPushButton *m_send = nullptr;
    Kind m_kind = Kind::Status;
    quint64 m_request = 0;
};

} // namespace tern
