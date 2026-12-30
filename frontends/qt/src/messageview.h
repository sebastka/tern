// Message display. The rendering policy is decided in Rust (tern-app); this
// widget only enforces it with QtWebEngine (§10).
#pragma once

#include "core.h"

#include <QWebEnginePage>
#include <QWebEngineUrlRequestInterceptor>
#include <QWebEngineUrlSchemeHandler>
#include <QWidget>

#include <atomic>
#include <functional>
#include <memory>

class QBoxLayout;
class QLabel;
class QHBoxLayout;
class QScrollArea;
class QPushButton;
class QCheckBox;
class QTextBrowser;
class QToolButton;
class QWebEngineView;
class QWebEngineProfile;

namespace tern {

class MessageBar;

inline constexpr auto Scheme = "tern-msg";

// Register the scheme; must run before QApplication is created.
void registerUrlScheme();

// Open a URL outside the app: OpenURI portal, falling back to QDesktopServices.
void openExternally(const QUrl &url);
// Open a local file with its default application (OpenURI portal OpenFile,
// falling back to QDesktopServices).
void openFileExternally(const QString &path);
// Where opened attachments are written; removed when Tern exits.
QString openedAttachmentsDir();

class SchemeHandler : public QWebEngineUrlSchemeHandler {
    Q_OBJECT
public:
    using QWebEngineUrlSchemeHandler::QWebEngineUrlSchemeHandler;
    void requestStarted(QWebEngineUrlRequestJob *job) override;
};

class RequestInterceptor : public QWebEngineUrlRequestInterceptor {
    Q_OBJECT
public:
    using QWebEngineUrlRequestInterceptor::QWebEngineUrlRequestInterceptor;
    void interceptRequest(QWebEngineUrlRequestInfo &info) override;
    void setAllowRemote(bool allow) { m_allowRemote = allow; }

private:
    std::atomic<bool> m_allowRemote{false};
};

class MessagePage : public QWebEnginePage {
    Q_OBJECT
public:
    using QWebEnginePage::QWebEnginePage;

Q_SIGNALS:
    void mailtoClicked(const QUrl &url);

protected:
    bool acceptNavigationRequest(const QUrl &url, NavigationType type, bool isMainFrame) override;
    QWebEnginePage *createWindow(WebWindowType type) override;
    void javaScriptConsoleMessage(JavaScriptConsoleMessageLevel, const QString &, int, const QString &) override {}
};

class MessageView : public QWidget {
    Q_OBJECT
public:
    explicit MessageView(QWidget *parent = nullptr);
    ~MessageView() override;

    void showMessage(const std::shared_ptr<ffi::MessageView> &view);
    void clear();
    Key currentKey() const { return m_key; }
    // Plain text of the displayed message (for quoting fallbacks).
    QString currentText() const;
    // All header fields instead of From/To/Cc/Date (kept across messages).
    bool showsAllHeaders() const;
    void setShowAllHeaders(bool on);
    // A button for the displayed message, next to its subject.
    void addMessageAction(QAction *action);
    // Scroll by about a page. `atEnd` is called instead if there is nothing
    // left to scroll in that direction.
    void scrollPage(bool down, const std::function<void()> &atEnd = {});
    // Open the source window for the displayed message.
    void viewSource();
    // Follow `[ui] dark_html` and the desktop's light or dark theme.
    void applyColorScheme();

Q_SIGNALS:
    void mailtoClicked(const QUrl &url);
    /// The pointer is over this link; empty if over none.
    void linkHovered(const QString &url);

protected:
    void changeEvent(QEvent *event) override;
    void resizeEvent(QResizeEvent *event) override;

private:
    void load();
    // A line in the middle instead of a message.
    void showNote(const QString &text);
    void applyColors();
    void fitAttachmentBar();
    void updateHeaderView();
    // To, Cc and Bcc with addresses; the first few of each unless expanded.
    void updateRecipients();
    void saveAttachment(quint32 index, const QString &filename);
    void openAttachment(quint32 index, const QString &filename);
    void importKey();
    void showContextMenu(const QPoint &pos);

    Key m_key;
    std::shared_ptr<ffi::MessageView> m_view;

    QWebEngineProfile *m_profile = nullptr;
    RequestInterceptor *m_interceptor = nullptr;
    MessagePage *m_page = nullptr;
    QWebEngineView *m_web = nullptr;

    QWidget *m_header = nullptr;
    // Hairline between header and message.
    QWidget *m_line = nullptr;
    // Subject and buttons; the buttons go below it in a narrow pane.
    QBoxLayout *m_titleRow = nullptr;
    QHBoxLayout *m_actionButtons = nullptr;
    QLabel *m_subject = nullptr;
    // Sender block: avatar, name, address, date, recipient summary.
    QWidget *m_senderBlock = nullptr;
    QLabel *m_avatar = nullptr;
    QLabel *m_senderName = nullptr;
    QLabel *m_senderEmail = nullptr;
    QLabel *m_date = nullptr;
    QLabel *m_recipients = nullptr;
    bool m_recipientsExpanded = false;
    QTextBrowser *m_allHeaders = nullptr;
    QToolButton *m_headersButton = nullptr;
    QToolButton *m_sourceButton = nullptr;
    MessageBar *m_securityBar = nullptr;
    MessageBar *m_remoteBar = nullptr;
    // This message carries the account's key (Autocrypt).
    MessageBar *m_setupBar = nullptr;
    QPushButton *m_import = nullptr;
    QScrollArea *m_attachmentBar = nullptr;
    QHBoxLayout *m_attachmentLayout = nullptr;
    QToolButton *m_plain = nullptr;
};

} // namespace tern
