#include "autocryptdialog.h"

#include <QComboBox>
#include <QDialogButtonBox>
#include <QFontDatabase>
#include <QLabel>
#include <QMessageBox>
#include <QPushButton>
#include <QVBoxLayout>

namespace tern {

AutocryptDialog::AutocryptDialog(const QList<std::pair<QString, QString>> &accounts, const QString &current,
                                 QWidget *parent)
    : QDialog(parent)
{
    setAttribute(Qt::WA_DeleteOnClose);
    setWindowTitle(tr("Autocrypt"));
    setMinimumWidth(480);

    m_accounts = new QComboBox(this);
    for (const auto &[id, name] : accounts)
        m_accounts->addItem(name, id);
    m_accounts->setCurrentIndex(qMax(0, m_accounts->findData(current)));
    m_accounts->setVisible(accounts.size() > 1);
    connect(m_accounts, &QComboBox::currentIndexChanged, this, [this] { request(Kind::Status); });

    m_state = new QLabel(this);
    m_state->setTextFormat(Qt::PlainText);
    m_state->setWordWrap(true);
    m_state->setTextInteractionFlags(Qt::TextSelectableByMouse);
    m_state->setAlignment(Qt::AlignTop | Qt::AlignLeft);

    auto *buttons = new QDialogButtonBox(QDialogButtonBox::Close, this);
    m_create = buttons->addButton(tr("Create Key"), QDialogButtonBox::ActionRole);
    m_send = buttons->addButton(tr("Use Key in Another Program…"), QDialogButtonBox::ActionRole);
    connect(m_create, &QPushButton::clicked, this, [this] { request(Kind::CreateKey); });
    connect(m_send, &QPushButton::clicked, this, &AutocryptDialog::sendSetup);
    connect(buttons, &QDialogButtonBox::rejected, this, &QDialog::reject);

    auto *layout = new QVBoxLayout(this);
    layout->setSpacing(12);
    layout->addWidget(m_accounts);
    layout->addWidget(m_state, 1);
    layout->addWidget(buttons);

    connect(bridge(), &EventBridge::autocryptReply, this, &AutocryptDialog::replied);
    request(Kind::Status);
}

void AutocryptDialog::request(Kind kind)
{
    m_kind = kind;
    ffi::AutocryptAction a{};
    a.kind = kind;
    // A later request replaces an earlier one, whose reply is then ignored.
    m_request = core().autocrypt(rs(m_accounts->currentData().toString()), std::move(a));
    m_accounts->setEnabled(kind == Kind::Status);
    m_create->setEnabled(false);
    m_send->setEnabled(false);
    if (kind != Kind::Status)
        m_state->setText(tr("One moment…"));
}

void AutocryptDialog::replied(const std::shared_ptr<ffi::AutocryptReply> &reply)
{
    if (reply->request != m_request)
        return;
    m_request = 0;
    m_accounts->setEnabled(true);

    const QString key = qs(reply->key);
    QStringList text;
    if (key.isEmpty()) {
        text << tr("This account has no key yet. Create one, or import the one you use in another mail program: "
                   "have it send you an Autocrypt Setup Message, and open that here.");
    } else {
        text << tr("Mail from this account tells others its key:\n%1").arg(key);
        text << (reply->prefer_encrypt ? tr("Mail is encrypted by default with everybody who prefers that, too.")
                                       : tr("Mail is only encrypted when you ask for it, or answer encrypted mail."));
        if (!reply->key_from_config)
            text << tr("The key is in your GnuPG keyring, without a passphrase. If it is lost, your encrypted mail "
                       "can't be read any more: keep a backup.");
    }
    text << tr("Correspondents with a known key: %1").arg(reply->peers);
    m_state->setText(text.join(QStringLiteral("\n\n")));
    // Wrapped lines count for the size of the window only like this.
    m_state->setMinimumHeight(m_state->heightForWidth(m_state->width()));
    m_create->setVisible(key.isEmpty());
    m_create->setEnabled(reply->enabled);
    m_send->setVisible(!key.isEmpty());
    m_send->setEnabled(reply->enabled);

    if (!reply->error.empty())
        QMessageBox::warning(this, tr("Autocrypt"), literal(qs(reply->error)));
    else if (m_kind == Kind::SendSetup)
        showCode(qs(reply->code));
}

void AutocryptDialog::sendSetup()
{
    if (QMessageBox::question(this, tr("Use Key in Another Program"),
                              tr("Tern sends the secret key of this account to its own address, locked with a code. "
                                 "Open that message in the other mail program and enter the code.\n\n"
                                 "Send it now?"))
        == QMessageBox::Yes)
        request(Kind::SendSetup);
}

void AutocryptDialog::showCode(const QString &code)
{
    // Three groups per line, as others show it.
    const QStringList groups = code.split(u'-');
    QStringList lines;
    for (qsizetype i = 0; i < groups.size(); i += 3)
        lines << groups.mid(i, 3).join(u'-');

    QDialog d(this);
    d.setWindowTitle(tr("Setup Code"));
    auto *intro = new QLabel(tr("The message is on its way. Enter this code in the other mail program:"), &d);
    intro->setWordWrap(true);
    auto *label = new QLabel(lines.join(QStringLiteral("-\n")), &d);
    QFont f = QFontDatabase::systemFont(QFontDatabase::FixedFont);
    f.setPointSizeF(f.pointSizeF() * 1.6);
    label->setFont(f);
    label->setAlignment(Qt::AlignCenter);
    label->setTextInteractionFlags(Qt::TextSelectableByMouse);
    auto *warning = new QLabel(tr("It isn't stored anywhere and won't be shown again. Whoever has the message and the "
                                  "code can read your encrypted mail: don't send the code to anybody."),
                               &d);
    warning->setWordWrap(true);
    auto *buttons = new QDialogButtonBox(QDialogButtonBox::Close, &d);
    connect(buttons, &QDialogButtonBox::rejected, &d, &QDialog::reject);
    auto *layout = new QVBoxLayout(&d);
    layout->setSpacing(12);
    for (QWidget *w : std::initializer_list<QWidget *>{intro, label, warning, buttons})
        layout->addWidget(w);
    d.exec();
}

} // namespace tern
