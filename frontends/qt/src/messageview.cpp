#include "messageview.h"

#include "look.h"
#include "messagebar.h"
#include "sourcewindow.h"

#include <QApplication>
#include <QBuffer>
#include <QCheckBox>
#include <QDBusConnection>
#include <QDBusUnixFileDescriptor>
#include <QDir>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QDateTime>
#include <QDesktopServices>
#include <QFile>
#include <QFileDialog>
#include <QFileInfo>
#include <QGuiApplication>
#include <QClipboard>
#include <QCoreApplication>
#include <QHBoxLayout>
#include <QLabel>
#include <QLocale>
#include <QMenu>
#include <QMimeDatabase>
#include <QMessageBox>
#include <QPushButton>
#include <QSignalBlocker>
#include <QPainter>
#include <QPainterPath>
#include <QPointer>
#include <QImageReader>
#include <QInputDialog>
#include <QLineEdit>
#include <QScrollArea>
#include <QScrollBar>
#include <QStandardPaths>
#include <QStyleHints>
#include <QTextBrowser>
#include <QToolButton>
#include <QVBoxLayout>
#include <QWebEngineContextMenuRequest>
#include <QWebEngineProfile>
#include <QWebEngineScript>
#include <QWebEngineSettings>
#include <QWebEngineUrlRequestJob>
#include <QWebEngineUrlScheme>
#include <QWebEngineView>

namespace tern {

static QPixmap photo(const QByteArray &data, int size, qreal dpr);

void registerUrlScheme()
{
    QWebEngineUrlScheme scheme(Scheme);
    scheme.setSyntax(QWebEngineUrlScheme::Syntax::Path);
    // Not a "local" scheme: local pages could never load remote content, and
    // we want to allow that per message. The CSP in each document and the
    // interceptor below do the blocking.
    scheme.setFlags({});
    QWebEngineUrlScheme::registerScheme(scheme);
}

void openExternally(const QUrl &url)
{
    // org.freedesktop.portal.OpenURI works on every desktop with
    // xdg-desktop-portal (and inside sandboxes); fall back otherwise.
    QDBusMessage call = QDBusMessage::createMethodCall(
        QStringLiteral("org.freedesktop.portal.Desktop"), QStringLiteral("/org/freedesktop/portal/desktop"),
        QStringLiteral("org.freedesktop.portal.OpenURI"), QStringLiteral("OpenURI"));
    call << QString() << QString::fromLatin1(url.toEncoded()) << QVariantMap{};
    auto *watcher = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(call, 5000));
    QObject::connect(watcher, &QDBusPendingCallWatcher::finished, watcher, [url](QDBusPendingCallWatcher *w) {
        if (w->isError())
            QDesktopServices::openUrl(url);
        w->deleteLater();
    });
}

QString openedAttachmentsDir()
{
    // $XDG_RUNTIME_DIR: per user, mode 0700, in memory (tmpfs), gone at logout.
    // Per process: another Tern (other profile) cleans up only its own.
    return QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation)
           + QStringLiteral("/tern/opened-%1").arg(QCoreApplication::applicationPid());
}

void openFileExternally(const QString &path)
{
    QFile file(path);
    if (!file.open(QIODevice::ReadOnly)) {
        QDesktopServices::openUrl(QUrl::fromLocalFile(path));
        return;
    }
    QDBusMessage call = QDBusMessage::createMethodCall(
        QStringLiteral("org.freedesktop.portal.Desktop"), QStringLiteral("/org/freedesktop/portal/desktop"),
        QStringLiteral("org.freedesktop.portal.OpenURI"), QStringLiteral("OpenFile"));
    call << QString() << QVariant::fromValue(QDBusUnixFileDescriptor(file.handle())) << QVariantMap{};
    auto *watcher = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(call, 5000));
    QObject::connect(watcher, &QDBusPendingCallWatcher::finished, watcher, [path](QDBusPendingCallWatcher *w) {
        if (w->isError())
            QDesktopServices::openUrl(QUrl::fromLocalFile(path));
        w->deleteLater();
    });
}

// ---------------------------------------------------------------- scheme

void SchemeHandler::requestStarted(QWebEngineUrlRequestJob *job)
{
    const auto res = core().resource(rs(job->requestUrl().toString()));
    if (!res.found) {
        job->fail(QWebEngineUrlRequestJob::UrlNotFound);
        return;
    }
    auto *buffer = new QBuffer(job);
    buffer->setData(QByteArray(reinterpret_cast<const char *>(res.data.data()), static_cast<qsizetype>(res.data.size())));
    buffer->open(QIODevice::ReadOnly);
    job->reply(qs(res.name).toUtf8(), buffer);
}

void RequestInterceptor::interceptRequest(QWebEngineUrlRequestInfo &info)
{
    const QString scheme = info.requestUrl().scheme();
    if (scheme == QLatin1String(Scheme) || scheme == u"data")
        return;
    const bool remote = scheme == u"http" || scheme == u"https";
    // Main-frame navigations are handled (and refused) by the page.
    if (remote && m_allowRemote && info.resourceType() != QWebEngineUrlRequestInfo::ResourceTypeMainFrame)
        return;
    info.block(true);
}

bool MessagePage::acceptNavigationRequest(const QUrl &url, NavigationType type, bool isMainFrame)
{
    if (type == NavigationTypeLinkClicked) {
        if (url.scheme() == u"mailto")
            Q_EMIT mailtoClicked(url);
        else if (url.scheme() == u"http" || url.scheme() == u"https")
            openExternally(url);
        return false;
    }
    // Only our own documents (and our own setHtml() placeholders) load.
    if (!isMainFrame || type == NavigationTypeFormSubmitted)
        return false;
    return url.scheme() == QLatin1String(Scheme) || (url.scheme() == u"data" && type == NavigationTypeTyped);
}

QWebEnginePage *MessagePage::createWindow(WebWindowType) { return nullptr; }

// ------------------------------------------------------------------ view

/// Names from mail can have any length. The end of a file name matters.
static QString shortened(const QString &s)
{
    constexpr qsizetype Max = 80;
    return s.size() <= Max ? s : s.left(Max / 2) + u'…' + s.right(Max / 2 - 1);
}

MessageView::MessageView(QWidget *parent) : QWidget(parent)
{
    // No storage name → off-the-record: no cookies, cache or storage on disk.
    m_profile = new QWebEngineProfile(this);
    m_profile->setHttpCacheType(QWebEngineProfile::MemoryHttpCache);
    m_profile->setPersistentCookiesPolicy(QWebEngineProfile::NoPersistentCookies);
    m_profile->setSpellCheckEnabled(false);
    m_profile->installUrlSchemeHandler(Scheme, new SchemeHandler(this));
    m_interceptor = new RequestInterceptor(this);
    m_profile->setUrlRequestInterceptor(m_interceptor);

    QWebEngineSettings *s = m_profile->settings();
    s->setAttribute(QWebEngineSettings::JavascriptEnabled, false);
    s->setAttribute(QWebEngineSettings::JavascriptCanOpenWindows, false);
    s->setAttribute(QWebEngineSettings::JavascriptCanAccessClipboard, false);
    s->setAttribute(QWebEngineSettings::LocalContentCanAccessRemoteUrls, false);
    s->setAttribute(QWebEngineSettings::LocalContentCanAccessFileUrls, false);
    s->setAttribute(QWebEngineSettings::PluginsEnabled, false);
    s->setAttribute(QWebEngineSettings::PdfViewerEnabled, false);
    s->setAttribute(QWebEngineSettings::AutoLoadIconsForPage, false);
    s->setAttribute(QWebEngineSettings::DnsPrefetchEnabled, false);
    s->setAttribute(QWebEngineSettings::NavigateOnDropEnabled, false);
    s->setAttribute(QWebEngineSettings::ScreenCaptureEnabled, false);
    s->setAttribute(QWebEngineSettings::WebGLEnabled, false);
    s->setAttribute(QWebEngineSettings::WebRTCPublicInterfacesOnly, true);
    s->setAttribute(QWebEngineSettings::ErrorPageEnabled, false);
    applyColorScheme();
    connect(QGuiApplication::styleHints(), &QStyleHints::colorSchemeChanged, this, &MessageView::applyColorScheme);

    m_page = new MessagePage(m_profile, this);
    connect(m_page, &MessagePage::mailtoClicked, this, &MessageView::mailtoClicked);
    connect(m_page, &QWebEnginePage::linkHovered, this, &MessageView::linkHovered);
    // A photo looked up in the background for the sender on screen.
    connect(bridge(), &EventBridge::avatarReady, this, [this](const QString &email, const QByteArray &image) {
        if (!m_view || email.compare(qs(m_view->sender.email), Qt::CaseInsensitive) != 0)
            return;
        if (const QPixmap pic = photo(image, 40, devicePixelRatioF()); !pic.isNull())
            m_avatar->setPixmap(pic);
    });
    m_web = new QWebEngineView(this);
    m_web->setPage(m_page);
    m_web->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(m_web, &QWidget::customContextMenuRequested, this, &MessageView::showContextMenu);

    // Header.
    m_header = new QWidget(this);
    auto *hl = new QVBoxLayout(m_header);
    hl->setContentsMargins(16, 12, 12, 12);
    hl->setSpacing(8);
    // One surface with the message below; layout() adds a hairline.
    m_header->setBackgroundRole(QPalette::Base);
    m_header->setForegroundRole(QPalette::Text);
    m_header->setAutoFillBackground(true);
    m_titleRow = new QBoxLayout(QBoxLayout::LeftToRight);
    m_subject = new QLabel(m_header);
    QFont f = m_subject->font();
    f.setWeight(QFont::DemiBold);
    f.setPointSizeF(f.pointSizeF() * 1.35);
    m_subject->setFont(f);
    m_subject->setWordWrap(true);
    // Else the longest word sets how narrow the window can be.
    m_subject->setMinimumWidth(1);
    // Others wrote these: never as HTML.
    m_subject->setTextFormat(Qt::PlainText);
    m_subject->setTextInteractionFlags(Qt::TextSelectableByMouse);
    // Same kind of control as Headers and Source: a toggle button.
    m_plain = new QToolButton(m_header);
    m_plain->setText(tr("Plain text"));
    m_plain->setIcon(QIcon::fromTheme(QStringLiteral("text-plain"), QIcon::fromTheme(QStringLiteral("text-x-generic"))));
    m_plain->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    m_plain->setAutoRaise(true);
    m_plain->setCheckable(true);
    m_plain->setToolTip(tr("Show the plain-text version"));
    connect(m_plain, &QToolButton::toggled, this, &MessageView::load);
    m_headersButton = new QToolButton(m_header);
    m_headersButton->setText(tr("Headers"));
    m_headersButton->setIcon(QIcon::fromTheme(QStringLiteral("view-list-details")));
    m_headersButton->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    m_headersButton->setAutoRaise(true);
    m_headersButton->setCheckable(true);
    m_headersButton->setToolTip(tr("Show all header fields"));
    connect(m_headersButton, &QToolButton::toggled, this, &MessageView::updateHeaderView);
    m_sourceButton = new QToolButton(m_header);
    m_sourceButton->setText(tr("Source"));
    m_sourceButton->setIcon(
        QIcon::fromTheme(QStringLiteral("view-source"), QIcon::fromTheme(QStringLiteral("text-x-generic"))));
    m_sourceButton->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    m_sourceButton->setAutoRaise(true);
    m_sourceButton->setToolTip(tr("View the message as received (Ctrl+U)"));
    connect(m_sourceButton, &QToolButton::clicked, this, &MessageView::viewSource);
    // Known by their icons; without an icon theme the text shows.
    for (QToolButton *b : {m_plain, m_headersButton, m_sourceButton})
        if (!b->icon().isNull())
            b->setToolButtonStyle(Qt::ToolButtonIconOnly);
    m_actionButtons = new QHBoxLayout;
    m_actionButtons->setSpacing(2);
    auto *buttons = new QHBoxLayout;
    buttons->setSpacing(2);
    // Right-aligned when below the subject (resizeEvent()).
    buttons->addStretch(1);
    buttons->addLayout(m_actionButtons);
    // What to do with the message, then how to look at it.
    buttons->addSpacing(8);
    buttons->addWidget(m_headersButton);
    buttons->addWidget(m_sourceButton);
    buttons->addWidget(m_plain);
    auto *buttonColumn = new QVBoxLayout;
    buttonColumn->addLayout(buttons);
    buttonColumn->addStretch(1);
    m_titleRow->setSpacing(2);
    m_titleRow->addWidget(m_subject, 1);
    m_titleRow->addLayout(buttonColumn);
    hl->addLayout(m_titleRow);

    // Sender block: [avatar] Name ............ date
    //                        address
    //                        To: Ann <ann@…>, Bob <bob@…>, +3 more
    //                        Cc: …
    m_senderBlock = new QWidget(m_header);
    auto *sl = new QHBoxLayout(m_senderBlock);
    sl->setContentsMargins(0, 0, 4, 0);
    sl->setSpacing(12);
    m_avatar = new QLabel(m_senderBlock);
    m_avatar->setFixedSize(40, 40);
    sl->addWidget(m_avatar, 0, Qt::AlignTop);
    auto *lines = new QVBoxLayout;
    lines->setSpacing(1);
    auto *nameRow = new QHBoxLayout;
    m_senderName = new QLabel(m_senderBlock);
    QFont nf = m_senderName->font();
    nf.setWeight(QFont::DemiBold);
    nf.setPointSizeF(nf.pointSizeF() * 1.05);
    m_senderName->setFont(nf);
    m_senderName->setTextFormat(Qt::PlainText);
    m_senderName->setMinimumWidth(1);
    m_senderName->setTextInteractionFlags(Qt::TextSelectableByMouse);
    m_date = new QLabel(m_senderBlock);
    m_date->setTextInteractionFlags(Qt::TextSelectableByMouse);
    nameRow->addWidget(m_senderName, 1);
    nameRow->addWidget(m_date, 0, Qt::AlignRight | Qt::AlignTop);
    lines->addLayout(nameRow);
    m_senderEmail = new QLabel(m_senderBlock);
    m_senderEmail->setTextFormat(Qt::PlainText);
    m_senderEmail->setMinimumWidth(1);
    m_senderEmail->setTextInteractionFlags(Qt::TextSelectableByMouse);
    lines->addWidget(m_senderEmail);
    m_recipients = new QLabel(m_senderBlock);
    m_recipients->setWordWrap(true);
    m_recipients->setMinimumWidth(1);
    m_recipients->setTextFormat(Qt::RichText);
    m_recipients->setTextInteractionFlags(Qt::TextBrowserInteraction);
    m_recipients->setOpenExternalLinks(false);
    connect(m_recipients, &QLabel::linkActivated, this, [this](const QString &link) {
        if (link == u"toggle") {
            m_recipientsExpanded = !m_recipientsExpanded;
            updateRecipients();
        }
    });
    lines->addWidget(m_recipients);
    sl->addLayout(lines, 1);
    // Secondary lines: fainter (applyColors()) and a bit smaller.
    for (QLabel *l : {m_senderEmail, m_date, m_recipients}) {
        QFont f = l->font();
        f.setPointSizeF(f.pointSizeF() * 0.92);
        l->setFont(f);
    }
    hl->addWidget(m_senderBlock);
    // Plain rich text only: no links are followed, no resources loaded.
    m_allHeaders = new QTextBrowser(m_header);
    m_allHeaders->setOpenLinks(false);
    m_allHeaders->setOpenExternalLinks(false);
    m_allHeaders->setWordWrapMode(QTextOption::WrapAtWordBoundaryOrAnywhere);
    m_allHeaders->setMaximumHeight(240);
    m_allHeaders->hide();
    hl->addWidget(m_allHeaders);
    m_securityBar = new MessageBar(m_header);
    hl->addWidget(m_securityBar);

    m_remoteBar = new MessageBar(m_header);
    m_remoteBar->setMessage(MessageBar::Information, tr("Remote content blocked"));
    m_remoteBar->setToolTip(tr("Loading pictures from the internet can tell the sender when and where you read this."));
    auto *load = new QPushButton(tr("Load"), m_remoteBar);
    connect(load, &QPushButton::clicked, this, [this] {
        if (m_key.valid())
            core().open_message(m_key.toFfi(), true);
    });
    m_remoteBar->addButton(load);
    hl->addWidget(m_remoteBar);

    m_setupBar = new MessageBar(m_header);
    m_import = new QPushButton(tr("Import Key…"), m_setupBar);
    connect(m_import, &QPushButton::clicked, this, &MessageView::importKey);
    m_setupBar->addButton(m_import);
    hl->addWidget(m_setupBar);

    // Scrolls: attachments must not decide how wide the window is.
    m_attachmentBar = new QScrollArea(m_header);
    m_attachmentBar->setFrameShape(QFrame::NoFrame);
    m_attachmentBar->setVerticalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    m_attachmentBar->setWidgetResizable(true);
    auto *files = new QWidget;
    m_attachmentLayout = new QHBoxLayout(files);
    m_attachmentLayout->setContentsMargins(0, 0, 0, 0);
    m_attachmentLayout->setSpacing(8);
    m_attachmentBar->setWidget(files);
    files->setAutoFillBackground(false);
    m_attachmentBar->viewport()->setAutoFillBackground(false);
    connect(m_attachmentBar->horizontalScrollBar(), &QScrollBar::rangeChanged, this,
            &MessageView::fitAttachmentBar);
    hl->addWidget(m_attachmentBar);

    auto *layout = new QVBoxLayout(this);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    layout->addWidget(m_header);
    m_line = new QWidget(this);
    m_line->setFixedHeight(1);
    m_line->setAutoFillBackground(true);
    layout->addWidget(m_line);
    layout->addWidget(m_web, 1);
    applyColors();
    clear();
}

MessageView::~MessageView()
{
    // Children are deleted in creation order, which would destroy the
    // profile before the page using it. Pages must go first.
    delete m_web;
    delete m_page;
}

void MessageView::scrollPage(bool down, const std::function<void()> &atEnd)
{
    // Runs in a world of its own: scripts in messages stay disabled.
    const QString script = QStringLiteral("(() => { const e = document.scrollingElement; if (!e) return false;"
                                          "const y = e.scrollTop;"
                                          "e.scrollBy({top: %1 * 0.9 * innerHeight, behavior: 'instant'});"
                                          "return Math.abs(e.scrollTop - y) >= 1; })()")
                               .arg(down ? 1 : -1);
    m_page->runJavaScript(script, QWebEngineScript::ApplicationWorld,
                          [guard = QPointer(this), key = m_key, atEnd](const QVariant &scrolled) {
                              if (guard && atEnd && guard->m_key == key && !scrolled.toBool())
                                  atEnd();
                          });
}

void MessageView::applyColorScheme()
{
    // Our plain-text document has dark colors of its own; Chromium leaves
    // such pages alone.
    const bool dark = QGuiApplication::styleHints()->colorScheme() == Qt::ColorScheme::Dark;
    m_profile->settings()->setAttribute(QWebEngineSettings::ForceDarkMode, dark && core().dark_html());
}

void MessageView::clear()
{
    m_key = {};
    m_view.reset();
    m_header->hide();
    m_line->hide();
    m_interceptor->setAllowRemote(false);
    showNote(tr("No message selected"));
}

void MessageView::showNote(const QString &text)
{
    const QPalette pal = QApplication::palette();
    m_web->setHtml(QStringLiteral("<body style='margin:0;height:100vh;display:grid;place-items:center;"
                                  "font:%1pt sans-serif;background:%2;color:%3'>%4</body>")
                       .arg(QApplication::font().pointSizeF())
                       .arg(pal.color(QPalette::Base).name(), look::faint(pal).name(), text.toHtmlEscaped()));
}

void MessageView::applyColors()
{
    const QPalette pal = QApplication::palette();
    for (QLabel *l : {m_senderEmail, m_date, m_recipients}) {
        QPalette p = pal;
        p.setColor(QPalette::WindowText, look::faint(pal));
        p.setColor(QPalette::Text, look::faint(pal));
        l->setPalette(p);
    }
    QPalette p = pal;
    p.setColor(QPalette::Window, look::line(pal));
    m_line->setPalette(p);
    // Behind a page while it loads: no white flash on dark desktops.
    m_page->setBackgroundColor(pal.color(QPalette::Base));
    if (m_view)
        updateRecipients();
    else
        showNote(tr("No message selected"));
}

void MessageView::changeEvent(QEvent *event)
{
    QWidget::changeEvent(event);
    if (event->type() == QEvent::ApplicationPaletteChange && m_line)
        applyColors();
}

QString MessageView::currentText() const { return m_view ? qs(m_view->text) : QString(); }

bool MessageView::showsAllHeaders() const { return m_headersButton->isChecked(); }

void MessageView::setShowAllHeaders(bool on) { m_headersButton->setChecked(on); }

void MessageView::addMessageAction(QAction *action)
{
    auto *button = new QToolButton(m_header);
    button->setDefaultAction(action); // the text shows if there is no icon
    button->setAutoRaise(true);
    m_actionButtons->addWidget(button);
}

void MessageView::resizeEvent(QResizeEvent *event)
{
    QWidget::resizeEvent(event);
    // In a narrow pane the buttons would leave no room for the subject.
    const auto direction = width() < 460 ? QBoxLayout::TopToBottom : QBoxLayout::LeftToRight;
    if (m_titleRow->direction() != direction)
        m_titleRow->setDirection(direction);
}

void MessageView::updateHeaderView()
{
    // The full list arrives with the body; until then the short form stays.
    const bool available = m_view && !m_view->headers.empty();
    const bool all = m_headersButton->isChecked() && available;
    m_allHeaders->setVisible(all);
    m_senderBlock->setVisible(!all);
    m_headersButton->setEnabled(available);
    m_headersButton->setToolTip(available ? tr("Show all header fields")
                                          : tr("The header fields are shown once the message is downloaded"));
}

void MessageView::viewSource()
{
    if (m_view)
        showMessageSource(this, m_key, qs(m_view->subject));
}

static QString escaped(const QString &s) { return s.toHtmlEscaped(); }

// A sender photo (PNG/JPEG/GIF, checked by the core) cropped to a circle.
// Null if it can't be decoded or claims absurd dimensions (a small file
// can still decode to gigabytes).
static QPixmap photo(const QByteArray &data, int size, qreal dpr)
{
    QBuffer buffer;
    buffer.setData(data);
    buffer.open(QIODevice::ReadOnly);
    QImageReader reader(&buffer);
    const QSize natural = reader.size();
    if (!natural.isValid() || natural.width() > 4096 || natural.height() > 4096)
        return {};
    const int px = qRound(size * dpr);
    // Cover the circle: scale the short side to it while decoding.
    reader.setScaledSize(natural.scaled(px, px, Qt::KeepAspectRatioByExpanding));
    const QImage img = reader.read();
    if (img.isNull())
        return {};
    QPixmap pm(px, px);
    pm.fill(Qt::transparent);
    QPainter p(&pm);
    p.setRenderHint(QPainter::Antialiasing);
    p.setRenderHint(QPainter::SmoothPixmapTransform);
    QPainterPath circle;
    circle.addEllipse(QRectF(0, 0, px, px));
    p.setClipPath(circle);
    p.drawImage(QPointF((px - img.width()) / 2.0, (px - img.height()) / 2.0), img);
    p.end();
    pm.setDevicePixelRatio(dpr);
    return pm;
}

static QString personText(const ffi::Person &p)
{
    const QString name = shortened(qs(p.name)), email = shortened(qs(p.email));
    if (name.isEmpty())
        return escaped(email);
    return QStringLiteral("%1 &lt;%2&gt;").arg(escaped(name), escaped(email));
}

void MessageView::importKey()
{
    if (!m_view || !m_key.valid())
        return;
    QString text = tr("Enter the setup code that your other mail program showed when it created this message.\n\n"
                      "Did somebody else send you a code, or is it in a message? Then don't import this key: "
                      "they could read your encrypted mail.");
    const QString begins = qs(m_view->setup_code_begins);
    if (!begins.isEmpty())
        text += QStringLiteral("\n\n") + tr("The code begins with %1.").arg(begins);
    bool ok = false;
    const QString code =
        QInputDialog::getText(this, tr("Import Key"), text, QLineEdit::Normal, begins, &ok).trimmed();
    if (!ok || code.isEmpty())
        return;
    const Key key = m_key;
    ffi::AutocryptAction a{};
    a.kind = ffi::AutocryptActionKind::Import;
    a.message = key.id;
    a.code = rs(code);
    m_import->setEnabled(false);
    const quint64 request = core().autocrypt(rs(key.account), std::move(a));
    auto *once = new QObject(this);
    connect(bridge(), &EventBridge::autocryptReply, once,
            [this, once, request](const std::shared_ptr<ffi::AutocryptReply> &r) {
                if (r->request != request)
                    return;
                once->deleteLater();
                m_import->setEnabled(true);
                if (r->error.empty())
                    QMessageBox::information(this, tr("Import Key"),
                                             tr("The key was added to your keyring. This account uses it from now on."));
                else
                    QMessageBox::warning(this, tr("Import Key"), literal(qs(r->error)));
            });
}

void MessageView::updateRecipients()
{
    if (!m_view)
        return;
    // One line per field, with addresses. Long lists are cut: they would push
    // the message out of the window.
    constexpr qsizetype MaxShown = 5;
    QStringList fields;
    bool isLong = false;
    const auto add = [&](const QString &field, const rust::Vec<ffi::Person> &people) {
        if (people.empty())
            return;
        QStringList shown;
        for (const auto &p : people)
            if (m_recipientsExpanded || shown.size() < MaxShown)
                shown << personText(p);
        const qsizetype more = static_cast<qsizetype>(people.size()) - shown.size();
        if (more > 0)
            shown << QStringLiteral("<a href=\"toggle\">%1</a>").arg(tr("+%1 more").arg(more).replace(u' ', QChar::Nbsp));
        isLong |= static_cast<qsizetype>(people.size()) > MaxShown;
        // Not arg(): names may contain "%1".
        fields << field + u' ' + shown.join(QStringLiteral(", "));
    };
    add(tr("To:"), m_view->to_people);
    add(tr("Cc:"), m_view->cc_people);
    add(tr("Bcc:"), m_view->bcc_people);
    QString html = fields.join(QStringLiteral("<br>"));
    if (m_recipientsExpanded && isLong)
        html += QStringLiteral(" &nbsp;<a href=\"toggle\">%1</a>").arg(tr("less"));
    // Rich text takes links from the application's palette, where they are
    // plain blue without a color scheme.
    const QPalette pal = QApplication::palette();
    const QColor link = look::mix(pal.color(QPalette::Active, QPalette::Highlight), pal.color(QPalette::Text), 0.2);
    html.replace(QStringLiteral("<a href=\"toggle\">"),
                 QStringLiteral("<a href=\"toggle\" style=\"color:%1\">").arg(link.name()));
    m_recipients->setText(html);
}

void MessageView::showMessage(const std::shared_ptr<ffi::MessageView> &view)
{
    const Key key = Key::from(view->key);
    const bool sameMessage = key == m_key;
    m_key = key;
    m_view = view;
    m_header->show();
    m_line->show();

    m_subject->setText(qs(view->subject).isEmpty() ? tr("(no subject)") : qs(view->subject));
    const QString senderName = qs(view->sender.name), senderEmail = qs(view->sender.email);
    // Fall back to the raw From text if the sender couldn't be parsed.
    m_senderName->setText(shortened(!senderName.isEmpty()    ? senderName
                                    : !senderEmail.isEmpty() ? senderEmail
                                                             : qs(view->from)));
    m_senderEmail->setText(senderName.isEmpty() ? QString() : shortened(senderEmail));
    m_senderEmail->setVisible(!senderName.isEmpty() && !senderEmail.isEmpty());
    // The sender's photo if the core has one (`[avatars]`), else initials.
    const QPixmap pic = view->avatar.empty()
                            ? QPixmap()
                            : photo(QByteArray(reinterpret_cast<const char *>(view->avatar.data()),
                                               static_cast<qsizetype>(view->avatar.size())),
                                    40, devicePixelRatioF());
    m_avatar->setPixmap(!pic.isNull() ? pic
                                      : look::avatar(senderName, senderEmail.isEmpty() ? qs(view->from) : senderEmail, 40,
                                               devicePixelRatioF()));
    const QDateTime when = QDateTime::fromSecsSinceEpoch(view->date).toLocalTime();
    m_date->setText(QLocale().toString(when, QLocale::ShortFormat));
    m_date->setToolTip(QLocale().toString(when, QLocale::LongFormat));
    if (!sameMessage)
        m_recipientsExpanded = false;
    updateRecipients();

    QString all = QStringLiteral("<table cellspacing='0' cellpadding='1'>");
    for (const auto &h : view->headers)
        all += QStringLiteral("<tr><td valign='top' style='white-space:pre'><b>%1:</b> </td><td>%2</td></tr>")
                   .arg(escaped(qs(h.name)), escaped(qs(h.value)));
    all += QStringLiteral("</table>");
    m_allHeaders->setHtml(all);
    updateHeaderView();

    // Security bar: encryption and signature state, as decided in Rust.
    QString sec;
    MessageBar::Kind kind = MessageBar::Information;
    if (view->decryption_failed) {
        sec = tr("This message is encrypted and could not be decrypted.");
        kind = MessageBar::Error;
    } else {
        QStringList parts;
        if (view->encrypted)
            parts << tr("Encrypted");
        switch (view->signature) {
        case ffi::SignatureState::Good:
            kind = MessageBar::Positive;
            break;
        case ffi::SignatureState::Warning:
        case ffi::SignatureState::Unknown:
            kind = MessageBar::Warning;
            break;
        case ffi::SignatureState::Bad:
            kind = MessageBar::Error;
            break;
        default:
            break;
        }
        if (!view->signature_text.empty())
            parts << qs(view->signature_text);
        sec = parts.join(QStringLiteral(" — "));
    }
    m_securityBar->setVisible(!sec.isEmpty());
    if (!sec.isEmpty())
        m_securityBar->setMessage(kind, sec);

    m_remoteBar->setVisible(view->has_remote_content && !view->remote_allowed);

    m_setupBar->setVisible(view->is_setup);
    m_import->setVisible(!view->setup_damaged);
    if (view->setup_damaged)
        m_setupBar->setMessage(MessageBar::Error, tr("This Autocrypt Setup Message is damaged. Create a new one in the "
                                                     "other mail program."));
    else if (view->is_setup)
        m_setupBar->setMessage(MessageBar::Information,
                               tr("This message contains the key of this account from another mail program."));

    // Attachments.
    while (QLayoutItem *item = m_attachmentLayout->takeAt(0)) {
        delete item->widget();
        delete item;
    }
    // Hostile mail can have any number: the rest goes into a menu.
    constexpr int MaxButtons = 30;
    QMenu *more = nullptr;
    int shown = 0;
    for (const auto &a : view->attachments) {
        const QString name = qs(a.filename);
        const QString label = QStringLiteral("%1 (%2)").arg(
            shortened(name), QLocale().formattedDataSize(static_cast<qint64>(a.size)));
        const quint32 index = a.index;
        // Click opens; the arrow offers Save As.
        QMenu *menu = nullptr;
        if (shown++ < MaxButtons) {
            const QString type = qs(a.content_type);
            const QMimeType mime = QMimeDatabase().mimeTypeForName(type);
            const QIcon clip = QIcon::fromTheme(QStringLiteral("mail-attachment"));
            auto *b = new look::Chip(mime.isValid() ? QIcon::fromTheme(mime.iconName(),
                                                                       QIcon::fromTheme(mime.genericIconName(), clip))
                                                    : clip,
                                     shortened(name), QLocale().formattedDataSize(static_cast<qint64>(a.size)),
                                     m_attachmentBar->widget());
            b->setToolTip(literal(tr("Open %1 (%2)").arg(name, qs(a.content_type))));
            menu = new QMenu(b);
            b->setMenu(menu);
            connect(b, &QToolButton::clicked, this, [this, index, name] { openAttachment(index, name); });
            m_attachmentLayout->addWidget(b);
            b->show(); // else fitAttachmentBar() doesn't count it yet
        } else {
            if (!more) {
                auto *b = new QToolButton(m_attachmentBar->widget());
                b->setText(tr("%n more", nullptr, static_cast<int>(view->attachments.size()) - MaxButtons));
                more = new QMenu(b);
                b->setMenu(more);
                b->setPopupMode(QToolButton::InstantPopup);
                m_attachmentLayout->addWidget(b);
                b->show();
            }
            menu = more->addMenu(QString(label).replace(u'&', QStringLiteral("&&")));
        }
        menu->addAction(QIcon::fromTheme(QStringLiteral("document-open")), tr("Open"), this,
                        [this, index, name] { openAttachment(index, name); });
        menu->addAction(QIcon::fromTheme(QStringLiteral("document-save-as")), tr("Save As…"), this,
                        [this, index, name] { saveAttachment(index, name); });
    }
    m_attachmentLayout->addStretch(1);
    m_attachmentBar->setVisible(!view->attachments.empty());
    m_attachmentBar->horizontalScrollBar()->setValue(0);
    fitAttachmentBar();

    {
        // A new message starts from `prefer_plain_text`; the button switches
        // between the two versions (HTML stays reachable). No load() from
        // the toggled signal here: it's called once below.
        const QSignalBlocker block(m_plain);
        if (!sameMessage)
            m_plain->setChecked(view->has_html && core().prefer_plain_text());
        if (!view->has_html)
            m_plain->setChecked(false);
        m_plain->setEnabled(view->has_html);
        m_plain->setToolTip(view->has_html ? tr("Show the plain-text version")
                                           : tr("This message has no HTML version"));
    }
    load();
}

void MessageView::fitAttachmentBar()
{
    const QScrollBar *bar = m_attachmentBar->horizontalScrollBar();
    m_attachmentBar->setFixedHeight(m_attachmentLayout->sizeHint().height()
                                    + (bar->maximum() > 0 ? bar->sizeHint().height() : 0));
}

void MessageView::load()
{
    if (!m_view)
        return;
    if (m_view->body_missing) {
        m_interceptor->setAllowRemote(false);
        showNote(tr("Downloading message…"));
        return;
    }
    const bool plain = m_plain->isChecked();
    m_interceptor->setAllowRemote(m_view->remote_allowed && !plain);
    m_web->load(QUrl(qs(plain ? m_view->text_url : m_view->url)));
}

void MessageView::saveAttachment(quint32 index, const QString &filename)
{
    const auto res = core().attachment(m_key.toFfi(), index);
    if (!res.found) {
        QMessageBox::warning(this, tr("Save Attachment"), tr("The attachment is no longer available."));
        return;
    }
    // Only the file name part; never trust paths from mail.
    const QString safeName = QFileInfo(filename).fileName();
    const QString dir = QStandardPaths::writableLocation(QStandardPaths::DownloadLocation);
    const QString path = QFileDialog::getSaveFileName(this, tr("Save Attachment"), dir + u'/' + safeName);
    if (path.isEmpty())
        return;
    QFile file(path);
    if (!file.open(QIODevice::WriteOnly)
        || file.write(reinterpret_cast<const char *>(res.data.data()), static_cast<qint64>(res.data.size()))
               != static_cast<qint64>(res.data.size())) {
        QMessageBox::warning(this, tr("Save Attachment"),
                             literal(tr("Could not write %1: %2").arg(path, file.errorString())));
    }
}

void MessageView::openAttachment(quint32 index, const QString &filename)
{
    const auto res = core().attachment(m_key.toFfi(), index);
    if (!res.found) {
        QMessageBox::warning(this, tr("Open Attachment"), tr("The attachment is no longer available."));
        return;
    }
    // A fresh directory per open, so equal names never clash; only the file
    // name part of the attachment's name is used.
    QString safeName = QFileInfo(filename).fileName();
    if (safeName.isEmpty() || safeName.startsWith(u'.'))
        safeName.prepend(QStringLiteral("attachment"));
    // File systems take 255 bytes; keep the end, which says what it is.
    while (safeName.toUtf8().size() > 200)
        safeName.remove(0, 1);
    // Programs, and what other programs run without asking.
    static const QStringList risky = {
        QStringLiteral("desktop"), QStringLiteral("sh"),   QStringLiteral("py"),    QStringLiteral("jar"),
        QStringLiteral("jnlp"),    QStringLiteral("exe"),  QStringLiteral("msi"),   QStringLiteral("bat"),
        QStringLiteral("cmd"),     QStringLiteral("ps1"),  QStringLiteral("vbs"),   QStringLiteral("js"),
        QStringLiteral("html"),    QStringLiteral("htm"),  QStringLiteral("xhtml"), QStringLiteral("shtml"),
        QStringLiteral("svg"),     QStringLiteral("lnk"),  QStringLiteral("scr"),   QStringLiteral("appimage"),
        QStringLiteral("run"),     QStringLiteral("deb"),  QStringLiteral("rpm"),   QStringLiteral("flatpakref"),
        QStringLiteral("xpi"),     QStringLiteral("docm"), QStringLiteral("xlsm"),  QStringLiteral("pptm"),
    };
    if (risky.contains(QFileInfo(safeName).suffix(), Qt::CaseInsensitive)
        && QMessageBox::question(this, tr("Open Attachment"),
                                 literal(tr("“%1” may contain a program. Only open it if you trust the sender and "
                                            "expected this file.\n\nOpen it?")
                                             .arg(safeName)),
                                 QMessageBox::Yes | QMessageBox::No, QMessageBox::No)
               != QMessageBox::Yes)
        return;
    const QString dir = openedAttachmentsDir() + u'/' + QString::number(QDateTime::currentMSecsSinceEpoch(), 36);
    if (!QDir().mkpath(dir)) {
        QMessageBox::warning(this, tr("Open Attachment"), tr("Could not create %1.").arg(dir));
        return;
    }
    QFile file(dir + u'/' + safeName);
    // Read-only for the user: it's a snapshot, edits wouldn't go anywhere.
    if (!file.open(QIODevice::WriteOnly | QIODevice::NewOnly)
        || file.write(reinterpret_cast<const char *>(res.data.data()), static_cast<qint64>(res.data.size()))
               != static_cast<qint64>(res.data.size())) {
        QMessageBox::warning(this, tr("Open Attachment"),
                             literal(tr("Could not write %1: %2").arg(file.fileName(), file.errorString())));
        return;
    }
    file.close();
    file.setPermissions(QFileDevice::ReadOwner);
    openFileExternally(file.fileName());
}

void MessageView::showContextMenu(const QPoint &pos)
{
    QMenu menu(this);
    const QWebEngineContextMenuRequest *req = m_web->lastContextMenuRequest();
    if (req && !req->selectedText().isEmpty())
        menu.addAction(QIcon::fromTheme(QStringLiteral("edit-copy")), tr("Copy"), this,
                       [this] { m_web->triggerPageAction(QWebEnginePage::Copy); });
    if (req && req->linkUrl().isValid()) {
        const QUrl link = req->linkUrl();
        menu.addAction(QIcon::fromTheme(QStringLiteral("edit-copy")), tr("Copy Link Address"), this,
                       [link] { QGuiApplication::clipboard()->setText(link.toString()); });
    }
    menu.addAction(QIcon::fromTheme(QStringLiteral("edit-select-all")), tr("Select All"), this,
                   [this] { m_web->triggerPageAction(QWebEnginePage::SelectAll); });
    menu.exec(m_web->mapToGlobal(pos));
}

} // namespace tern
