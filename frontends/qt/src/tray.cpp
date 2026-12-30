#include "tray.h"

#include <QApplication>
#include <QMenu>
#include <QPainter>
#include <QPixmap>

namespace tern {

// The icon with a dot in the corner, in the sizes trays use.
static QIcon withDot(const QIcon &icon)
{
    QIcon out;
    for (const int size : {16, 22, 24, 32, 44, 48, 64}) {
        QPixmap pm = icon.pixmap(QSize(size, size), 1.0);
        if (pm.isNull())
            continue;
        QPainter p(&pm);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(Qt::NoPen);
        const qreal radius = pm.width() * 0.2;
        const QPointF center(pm.width() - radius - 0.5, pm.height() - radius - 0.5);
        // A gap around it, so that it stands out on any icon and panel.
        p.setCompositionMode(QPainter::CompositionMode_Clear);
        p.setBrush(Qt::black);
        p.drawEllipse(center, radius * 1.35, radius * 1.35);
        p.setCompositionMode(QPainter::CompositionMode_SourceOver);
        p.setBrush(QColor(0xda, 0x44, 0x53));
        p.drawEllipse(center, radius, radius);
        p.end();
        out.addPixmap(pm);
    }
    return out;
}

TrayIcon::TrayIcon(const QString &profile, QObject *parent)
    : QSystemTrayIcon(parent), m_profile(profile), m_menu(std::make_unique<QMenu>()),
      m_plain(QApplication::windowIcon()), m_dotted(withDot(m_plain))
{
    m_menu->addAction(QApplication::windowIcon(), tr("Show Tern"), this, &TrayIcon::showRequested);
    m_menu->addAction(QIcon::fromTheme(QStringLiteral("mail-message-new")), tr("New Message"), this,
                      &TrayIcon::composeRequested);
    m_menu->addSeparator();
    m_menu->addAction(QIcon::fromTheme(QStringLiteral("application-exit")), tr("Quit"), this,
                      &TrayIcon::quitRequested);
    setContextMenu(m_menu.get());
    connect(this, &QSystemTrayIcon::activated, this, [this](ActivationReason reason) {
        if (reason == Trigger)
            Q_EMIT toggleRequested();
    });
    setUnread(0);
}

TrayIcon::~TrayIcon()
{
    hide();
    setContextMenu(nullptr);
}

void TrayIcon::setUnread(quint32 count)
{
    setIcon(count > 0 ? m_dotted : m_plain);
    // Several profiles can run at once, each with its icon.
    const QString name = QStringLiteral("Tern – ") + m_profile;
    setToolTip(count > 0 ? name + u'\n' + tr("Unread messages: %1").arg(count) : name);
}

} // namespace tern
