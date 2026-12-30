// Icon in the system tray, shown with `[ui] close_to_tray`.
#pragma once

#include <QIcon>
#include <QSystemTrayIcon>

#include <memory>

class QMenu;

namespace tern {

class TrayIcon : public QSystemTrayIcon {
    Q_OBJECT
public:
    explicit TrayIcon(const QString &profile, QObject *parent = nullptr);
    ~TrayIcon() override;

    // A dot on the icon if there is any; the number is in the tooltip.
    void setUnread(quint32 count);

Q_SIGNALS:
    // Clicked: show the window, or hide it if the user is looking at it.
    void toggleRequested();
    void showRequested();
    void composeRequested();
    void quitRequested();

private:
    QString m_profile;
    // QSystemTrayIcon doesn't own its menu.
    std::unique_ptr<QMenu> m_menu;
    QIcon m_plain;
    QIcon m_dotted;
};

} // namespace tern
