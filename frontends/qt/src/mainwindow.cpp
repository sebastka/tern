#include "mainwindow.h"

#include "autocryptdialog.h"
#include "composewindow.h"
#include "configwindow.h"
#include "delegates.h"
#include "look.h"
#include "messagelistmodel.h"
#include "messageview.h"
#include "sievewindow.h"
#include "sound.h"
#include "sourcewindow.h"
#include "tray.h"

#include <QAction>
#include <QApplication>
#include <QCloseEvent>
#include <QDir>
#include <QHBoxLayout>
#include <QHeaderView>
#include <QLabel>
#include <QLineEdit>
#include <QMenuBar>
#include <QMessageBox>
#include <QProgressBar>
#include <QScrollBar>
#include <QSettings>
#include <QSplitter>
#include <QStandardPaths>
#include <QStatusBar>
#include <QTimer>
#include <QToolBar>
#include <QToolButton>
#include <QVBoxLayout>
#include <QTreeView>
#include <QWindow>

#include <utility>

namespace tern {

MainWindow::MainWindow(const QString &profile, QWidget *parent) : QMainWindow(parent), m_profile(profile)
{
    // The desktop appends the application name ("private — Tern").
    setWindowTitle(profile);

    // UI state is unimportant, persistent data: $XDG_STATE_HOME (§7). The
    // config directory is never written.
    const QString stateDir = QStandardPaths::writableLocation(QStandardPaths::GenericStateLocation)
                             + QStringLiteral("/tern");
    QDir().mkpath(stateDir);
    m_settings = new QSettings(stateDir + QStringLiteral("/qt-%1.ini").arg(profile), QSettings::IniFormat, this);

    m_folderModel = new FolderModel(this);
    m_folders = new look::RowView(this);
    m_folders->setModel(m_folderModel);
    m_folders->setHeaderHidden(true);
    // Unread counts as badges; a lighter indent for deep hierarchies.
    m_folders->setItemDelegate(new BadgeDelegate(FolderModel::UnreadRole, m_folders));
    m_folders->setIndentation(16);
    m_folders->setTextElideMode(Qt::ElideRight);
    // One surface with the toolbar; mail is on the lighter one.
    m_folders->viewport()->setBackgroundRole(QPalette::Window);
    m_folders->setDragDropMode(QAbstractItemView::DropOnly);
    m_folders->setDropIndicatorShown(true);
    m_folders->setDefaultDropAction(Qt::MoveAction);
    connect(m_folders->selectionModel(), &QItemSelectionModel::currentChanged, this, &MainWindow::folderSelected);
    // An account's name has nothing to open but its configuration.
    connect(m_folders, &QTreeView::clicked, this, [this](const QModelIndex &idx) {
        if (idx.parent().isValid())
            return;
        const QString account = m_folderModel->idAt(idx).account;
        // The open folder stays the selected one.
        if (const QModelIndex open = m_folderModel->indexOf(m_folder); open.isValid())
            m_folders->setCurrentIndex(open);
        showConfig(account);
    });
    m_folders->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(m_folders, &QWidget::customContextMenuRequested, this, [this](const QPoint &pos) {
        const QModelIndex idx = m_folders->indexAt(pos);
        if (!idx.isValid() || idx.parent().isValid())
            return;
        const QString account = m_folderModel->idAt(idx).account;
        QMenu menu(this);
        menu.addAction(QIcon::fromTheme(QStringLiteral("configure")), tr("Account Configuration"), this,
                       [this, account] { showConfig(account); });
        menu.exec(m_folders->viewport()->mapToGlobal(pos));
    });

    m_listModel = new MessageListModel(this);
    m_list = new look::RowView(this);
    m_header = new look::ColumnHeader(m_list);
    m_list->setHeader(m_header);
    connect(m_header, &look::ColumnHeader::widthsChanged, this, &MainWindow::saveColumnWidths);
    m_list->setModel(m_listModel);
    m_tableDelegate = new TableDelegate(m_list);
    m_cardDelegate = new CardDelegate(m_listModel, m_list);
    m_list->setRootIsDecorated(false);
    m_list->setUniformRowHeights(true);
    m_list->setSelectionMode(QAbstractItemView::ExtendedSelection);
    m_list->setDragEnabled(true);
    m_list->setDragDropMode(QAbstractItemView::DragOnly);
    m_list->setTextElideMode(Qt::ElideRight);
    m_list->header()->setStretchLastSection(false);
    // Column order comes from the config (`[ui.message_list]`).
    m_list->header()->setSectionsMovable(false);
    connect(m_list->selectionModel(), &QItemSelectionModel::currentChanged, this, &MainWindow::messageActivated);
    // Enter or double click (by the platform's convention).
    connect(m_list, &QTreeView::activated, this, [this] {
        if (inDrafts())
            editDraft();
    });
    connect(m_list->selectionModel(), &QItemSelectionModel::selectionChanged, this, &MainWindow::updateActions);
    // Date section headers span the whole row.
    connect(m_listModel, &QAbstractItemModel::modelReset, this, [this] {
        for (const int row : m_listModel->headerRows())
            m_list->setFirstColumnSpanned(row, {}, true);
    });

    m_view = new MessageView(this);
    // Where a link really leads.
    connect(m_view, &MessageView::linkHovered, this, [this](const QString &url) {
        url.isEmpty() ? statusBar()->clearMessage() : statusBar()->showMessage(url);
    });
    connect(m_view, &MessageView::mailtoClicked, this,
            [this](const QUrl &url) { openMailto(QString::fromLatin1(url.toEncoded())); });

    // Above the list: the folder's name, and the quick filters
    // (createActions()).
    m_listPane = new QWidget(this);
    m_listPane->setBackgroundRole(QPalette::Base);
    m_listPane->setAutoFillBackground(true);
    m_listTitle = new QLabel(m_listPane);
    m_listTitle->setTextFormat(Qt::PlainText);
    m_listTitle->setForegroundRole(QPalette::Text);
    m_listTitle->setMinimumWidth(1);
    QFont titleFont = m_listTitle->font();
    titleFont.setWeight(QFont::DemiBold);
    titleFont.setPointSizeF(titleFont.pointSizeF() * 1.2);
    m_listTitle->setFont(titleFont);
    m_listBar = new QHBoxLayout;
    m_listBar->setContentsMargins(14, 8, 8, 6);
    m_listBar->setSpacing(2);
    m_listBar->addWidget(m_listTitle, 1);
    auto *paneLayout = new QVBoxLayout(m_listPane);
    paneLayout->setContentsMargins({});
    paneLayout->setSpacing(0);
    paneLayout->addLayout(m_listBar);
    paneLayout->addWidget(m_list, 1);

    m_vsplit = new look::Splitter(Qt::Vertical, this);
    m_vsplit->addWidget(m_listPane);
    m_vsplit->addWidget(m_view);
    m_vsplit->setStretchFactor(1, 2);
    m_hsplit = new look::Splitter(Qt::Horizontal, this);
    m_hsplit->addWidget(m_folders);
    m_hsplit->addWidget(m_vsplit);
    m_hsplit->setStretchFactor(1, 4);
    setCentralWidget(m_hsplit);

    m_status = new QLabel(this);
    m_status->setContentsMargins(8, 0, 0, 0);
    statusBar()->setSizeGripEnabled(false);
    m_progress = new QProgressBar(this);
    m_progress->setMaximumWidth(220);
    m_progress->setTextVisible(true);
    m_progress->hide();
    m_issuesButton = new QToolButton(this);
    m_issuesButton->setIcon(QIcon::fromTheme(QStringLiteral("dialog-warning")));
    m_issuesButton->setText(tr("Configuration problems"));
    m_issuesButton->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    m_issuesButton->setAutoRaise(true);
    m_issuesButton->hide();
    connect(m_issuesButton, &QToolButton::clicked, this, &MainWindow::showConfigIssues);
    m_signInButton = new QToolButton(this);
    m_signInButton->setIcon(QIcon::fromTheme(QStringLiteral("dialog-password")));
    m_signInButton->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    m_signInButton->setAutoRaise(true);
    m_signInButton->setToolTip(tr("Sign in with your web browser"));
    m_signInButton->hide();
    connect(m_signInButton, &QToolButton::clicked, this, [this] {
        if (!m_signIn.isEmpty())
            core().sign_in(rs(m_signIn.firstKey()));
    });
    statusBar()->addWidget(m_status, 1);
    statusBar()->addPermanentWidget(m_signInButton);
    statusBar()->addPermanentWidget(m_issuesButton);
    statusBar()->addPermanentWidget(m_progress);

    m_threaded = core().threaded_by_default();
    createActions();
    restoreState();
    applyListLayout();
    applyMenuStyle();

    EventBridge *b = bridge();
    connect(b, &EventBridge::folderTreeChanged, this, &MainWindow::refreshFolders);
    connect(b, &EventBridge::listChanged, this, &MainWindow::listChanged);
    connect(b, &EventBridge::rowsChanged, m_listModel, &MessageListModel::refreshRows);
    connect(b, &EventBridge::messageLoaded, this, &MainWindow::messageLoaded);
    connect(b, &EventBridge::composeReady, this, [this](const std::shared_ptr<ffi::Draft> &d) { openDraft(*d); });
    connect(b, &EventBridge::accountStatus, this, &MainWindow::accountStatus);
    connect(b, &EventBridge::progress, this, &MainWindow::progress);
    connect(b, &EventBridge::configChanged, this, &MainWindow::configChanged);
    connect(b, &EventBridge::sendResult, this, [this](bool ok, const QString &text) {
        if (ok)
            statusBar()->showMessage(text, 5000);
        else
            QMessageBox::warning(this, tr("Sending Mail"), literal(text));
    });
    connect(b, &EventBridge::error, this, [this](const QString &text) { statusBar()->showMessage(text, 10000); });
    connect(b, &EventBridge::openUrl, this, [this](const QString &url) {
        openExternally(QUrl::fromEncoded(url.toUtf8()));
        statusBar()->showMessage(tr("Finish signing in in your web browser"), 10000);
    });
    connect(b, &EventBridge::raiseWindow, this, &MainWindow::raiseFromOtherInstance);
    connect(b, &EventBridge::composeMailto, this, [this](const QString &url, const QString &token) {
        // The composer takes the focus, not this window.
        if (!token.isEmpty())
            qputenv("XDG_ACTIVATION_TOKEN", token.toUtf8());
        openMailto(url);
    });
    connect(b, &EventBridge::playSound, this, [](const QString &sound) { playThemeSound(sound); });
    connect(b, &EventBridge::showMessage, this, &MainWindow::showNotifiedMessage);

    configChanged(qsl(core().config_issues()));
    refreshFolders();
    updateActions();
}

MainWindow::~MainWindow() = default;

void MainWindow::createActions()
{
    auto action = [this](const QString &icon, const QString &text, const QKeySequence &key, auto slot) {
        auto *a = new QAction(QIcon::fromTheme(icon), text, this);
        if (!key.isEmpty())
            a->setShortcut(key);
        connect(a, &QAction::triggered, this, slot);
        return a;
    };
    QAction *sync = action(QStringLiteral("mail-receive"), tr("Get Mail"), QKeySequence(Qt::Key_F5),
                           [] { core().sync_now(); });
    QAction *newMsg = action(QStringLiteral("mail-message-new"), tr("New Message"), QKeySequence::New,
                             &MainWindow::compose);
    m_editDraftAct = action(QStringLiteral("document-edit"), tr("Edit Draft"), QKeySequence(Qt::CTRL | Qt::Key_E),
                            &MainWindow::editDraft);
    m_replyAct = action(QStringLiteral("mail-reply-sender"), tr("Reply"), QKeySequence(Qt::CTRL | Qt::Key_R),
                        [this] { reply(ffi::ReplyMode::Reply); });
    m_replyAllAct = action(QStringLiteral("mail-reply-all"), tr("Reply All"),
                           QKeySequence(Qt::CTRL | Qt::SHIFT | Qt::Key_R), [this] { reply(ffi::ReplyMode::ReplyAll); });
    m_forwardAct = action(QStringLiteral("mail-forward"), tr("Forward"), QKeySequence(Qt::CTRL | Qt::Key_L),
                          [this] { reply(ffi::ReplyMode::Forward); });
    m_archiveAct = action(QStringLiteral("mail-move"), tr("Archive"), QKeySequence(Qt::Key_A),
                          &MainWindow::archiveSelected);
    // Breeze has no mail-move icon.
    m_archiveAct->setIcon(QIcon::fromTheme(
        QStringLiteral("archive-insert"),
        QIcon::fromTheme(QStringLiteral("mail-archive"), QIcon::fromTheme(QStringLiteral("folder-download")))));
    m_deleteAct = action(QStringLiteral("edit-delete"), tr("Delete"), QKeySequence::Delete,
                         &MainWindow::deleteSelected);
    m_markReadAct = action(QStringLiteral("mail-mark-read"), tr("Mark as Read"), QKeySequence(Qt::Key_M),
                           [this] { markRead(true); });
    m_markUnreadAct = action(QStringLiteral("mail-mark-unread"), tr("Mark as Unread"),
                             QKeySequence(Qt::SHIFT | Qt::Key_M), [this] { markRead(false); });
    m_flagAct = action(QStringLiteral("mail-mark-important"), tr("Toggle Flag"), QKeySequence(Qt::Key_S),
                       &MainWindow::toggleFlag);
    if (!QIcon::hasThemeIcon(QStringLiteral("mail-mark-important")))
        m_flagAct->setIcon(QIcon::fromTheme(QStringLiteral("flag")));
    m_filtersAct = action(QStringLiteral("view-filter"), tr("Server Filters…"), {}, &MainWindow::editFilters);
    m_autocryptAct = action(QStringLiteral("password-copy"), tr("Autocrypt…"), {}, &MainWindow::showAutocrypt);
    m_threadedAct = action(QStringLiteral("view-list-tree"), tr("Threaded View"), QKeySequence(Qt::Key_T), [this] {
        m_threaded = m_threadedAct->isChecked();
        reopenList();
    });
    QAction *nextUnread = action(QStringLiteral("go-down"), tr("Next Unread"), QKeySequence(Qt::Key_N),
                             [this] { goToUnread(true); });
    QAction *previousUnread = action(QStringLiteral("go-up"), tr("Previous Unread"), QKeySequence(Qt::Key_P),
                                 [this] { goToUnread(false); });
    QAction *readOn = action({}, tr("Scroll or Next Unread"), QKeySequence(Qt::Key_Space),
                             [this] { m_view->scrollPage(true, [this] { goToUnread(true); }); });
    QAction *scrollUp = action({}, tr("Scroll Up"), QKeySequence(Qt::SHIFT | Qt::Key_Space),
                               [this] { m_view->scrollPage(false); });
    m_threadedAct->setCheckable(true);
    m_threadedAct->setChecked(m_threaded);
    m_sourceAct = action(QStringLiteral("view-source"), tr("View Source"), QKeySequence(Qt::CTRL | Qt::Key_U),
                         &MainWindow::viewSource);
    if (!QIcon::hasThemeIcon(QStringLiteral("view-source")))
        m_sourceAct->setIcon(QIcon::fromTheme(QStringLiteral("text-x-generic")));
    // Single-key shortcuts only while the message list has focus, so typing
    // elsewhere (search) isn't hijacked.
    for (QAction *a : {m_archiveAct, m_deleteAct, m_markReadAct, m_markUnreadAct, m_flagAct, m_threadedAct}) {
        a->setShortcutContext(Qt::WidgetWithChildrenShortcut);
        m_list->addAction(a);
    }
    // Reading keys work in the message too.
    for (QAction *a : {nextUnread, previousUnread, readOn, scrollUp}) {
        a->setShortcutContext(Qt::WidgetWithChildrenShortcut);
        m_list->addAction(a);
        m_view->addAction(a);
    }

    // The same in the message itself. These act on the message shown, never on
    // the selection, which can be several messages.
    auto viewAction = [this](const QAction *like, const QString &tip, void (*run)(const Key &)) {
        auto *a = new QAction(like->icon(), like->text(), this);
        a->setToolTip(tip);
        connect(a, &QAction::triggered, this, [this, run] {
            if (const Key key = m_view->currentKey(); key.valid())
                run(key);
        });
        m_view->addMessageAction(a);
        return a;
    };
    viewAction(m_forwardAct, tr("Forward this message"),
               [](const Key &key) { core().prepare_reply(key.toFfi(), ffi::ReplyMode::Forward); });
    m_archiveShownAct = viewAction(m_archiveAct, tr("Archive this message"), [](const Key &key) {
        const auto keys = toFfi({key});
        core().archive_messages(slice(keys));
    });
    viewAction(m_deleteAct, tr("Delete this message"), [](const Key &key) {
        const auto keys = toFfi({key});
        core().delete_messages(slice(keys));
    });

    QToolBar *tb = addToolBar(tr("Main"));
    tb->setObjectName(QStringLiteral("mainToolBar"));
    tb->setMovable(false);
    tb->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    tb->addAction(sync);
    tb->addAction(newMsg);
    tb->addSeparator();
    tb->addAction(m_editDraftAct);
    tb->addAction(m_replyAct);
    tb->addAction(m_replyAllAct);
    tb->addAction(m_forwardAct);
    tb->addSeparator();
    tb->addAction(m_archiveAct);
    tb->addAction(m_deleteAct);
    tb->addAction(m_flagAct);
    // Text only on what starts or answers a message; the others are known by
    // their icon and have a tooltip. (Icons without a theme fall back to text.)
    for (QAction *a : {sync, m_replyAllAct, m_forwardAct, m_archiveAct, m_deleteAct, m_flagAct})
        a->setPriority(QAction::LowPriority);

    m_search = new look::SearchField(this);
    m_search->setPlaceholderText(tr("Search messages…"));
    m_search->setMaximumWidth(360);
    m_searchTimer = new QTimer(this);
    m_searchTimer->setSingleShot(true);
    m_searchTimer->setInterval(300);
    connect(m_search, &QLineEdit::textChanged, m_searchTimer, qOverload<>(&QTimer::start));
    connect(m_searchTimer, &QTimer::timeout, this, &MainWindow::reopenList);
    auto *spacer = new QWidget(this);
    spacer->setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Preferred);
    tb->addWidget(spacer);
    // Quick filters: combine with each other and with the search text.
    auto filter = [this](const QString &icon, const QString &text, const QString &tip, bool ffi::ListFilter::*field) {
        auto *a = new QAction(QIcon::fromTheme(icon), text, this);
        a->setCheckable(true);
        a->setToolTip(tip);
        connect(a, &QAction::toggled, this, [this, field](bool on) {
            m_filter.*field = on;
            reopenList();
        });
        auto *button = new QToolButton(m_listPane);
        button->setDefaultAction(a); // the text shows if there is no icon
        button->setAutoRaise(true);
        m_listBar->addWidget(button);
    };
    filter(QStringLiteral("mail-unread"), tr("Unread"), tr("Show only unread messages"), &ffi::ListFilter::unread);
    filter(QStringLiteral("flag"), tr("Flagged"), tr("Show only flagged messages"), &ffi::ListFilter::flagged);
    filter(QStringLiteral("mail-attachment"), tr("Attachments"), tr("Show only messages with attachments"),
           &ffi::ListFilter::attachments);
    m_allFoldersAct = new QAction(QIcon::fromTheme(QStringLiteral("folder")), tr("All Folders"), this);
    m_allFoldersAct->setCheckable(true);
    m_allFoldersAct->setPriority(QAction::LowPriority);
    m_allFoldersAct->setToolTip(tr("Search all folders of the account, not only this one"));
    connect(m_allFoldersAct, &QAction::toggled, this, [this] {
        if (!m_search->text().isEmpty())
            reopenList();
    });
    tb->addAction(m_allFoldersAct);
    tb->addWidget(m_search);
    auto *focusSearch = new QAction(this);
    focusSearch->setShortcut(QKeySequence::Find);
    connect(focusSearch, &QAction::triggered, this, [this] {
        m_search->setFocus();
        m_search->selectAll();
    });
    addAction(focusSearch);

    QMenu *file = menuBar()->addMenu(tr("&File"));
    file->addAction(newMsg);
    file->addAction(sync);
    file->addSeparator();
    file->addAction(QIcon::fromTheme(QStringLiteral("application-exit")), tr("&Quit"), QKeySequence::Quit, this,
                    &MainWindow::quit);
    QMenu *view = menuBar()->addMenu(tr("&View"));
    view->addAction(m_threadedAct);
    view->addSeparator();
    for (QAction *a : {nextUnread, previousUnread, readOn, scrollUp})
        view->addAction(a);
    QMenu *msg = menuBar()->addMenu(tr("&Message"));
    for (QAction *a : {m_editDraftAct, m_replyAct, m_replyAllAct, m_forwardAct})
        msg->addAction(a);
    msg->addSeparator();
    for (QAction *a : {m_markReadAct, m_markUnreadAct, m_flagAct})
        msg->addAction(a);
    msg->addSeparator();
    msg->addAction(m_archiveAct);
    msg->addAction(m_deleteAct);
    msg->addSeparator();
    msg->addAction(m_sourceAct);
    QMenu *tools = menuBar()->addMenu(tr("&Tools"));
    tools->addAction(m_filtersAct);
    tools->addAction(m_autocryptAct);
    tools->addSeparator();
    tools->addAction(tr("Account Configuration"), this, [this] {
        if (const QString account = composeAccount(); !account.isEmpty())
            showConfig(account);
    });
    tools->addAction(QIcon::fromTheme(QStringLiteral("configure")), tr("Global Configuration"), this,
                     [this] { showConfig({}); });
    QMenu *help = menuBar()->addMenu(tr("&Help"));
    help->addAction(tr("Configuration Problems…"), this, &MainWindow::showConfigIssues);
    help->addAction(tr("About Tern"), this, [this] {
        QMessageBox::about(this, tr("About Tern"),
                           tr("<b>Tern</b> %1<br>A mail client that speaks IMAP, SMTP and JMAP.<br>"
                              "Configuration: <tt>$XDG_CONFIG_HOME/tern/</tt>")
                               .arg(QStringLiteral(TERN_VERSION)));
    });

    // The same menus behind a button, at the end of the toolbar.
    auto *menu = new QMenu(this);
    for (QMenu *m : {file, view, msg, tools, help}) {
        menu->addMenu(m);
        // A hidden menu bar doesn't deliver shortcuts. Those of single keys
        // belong to the list and the message, and stay there.
        for (QAction *a : m->actions())
            if (a->shortcutContext() == Qt::WindowShortcut)
                addAction(a);
    }
    auto *menuButton = new QToolButton(this);
    menuButton->setIcon(QIcon::fromTheme(QStringLiteral("application-menu"),
                                         QIcon::fromTheme(QStringLiteral("open-menu-symbolic"))));
    menuButton->setText(menuButton->icon().isNull() ? QStringLiteral("☰") : tr("Menu"));
    menuButton->setToolTip(tr("Menu (F10)"));
    menuButton->setPopupMode(QToolButton::InstantPopup);
    menuButton->setMenu(menu);
    if (!menuButton->icon().isNull())
        menuButton->setToolButtonStyle(Qt::ToolButtonIconOnly);
    m_menuButtonAct = tb->addWidget(menuButton);
    auto *openMenu = new QAction(this);
    openMenu->setShortcut(QKeySequence(Qt::Key_F10));
    connect(openMenu, &QAction::triggered, menuButton, [this, menuButton] {
        if (m_menuButtonAct->isVisible())
            menuButton->showMenu();
    });
    addAction(openMenu);

    m_list->setContextMenuPolicy(Qt::ActionsContextMenu);
    for (QAction *a : {m_editDraftAct, m_replyAct, m_replyAllAct, m_forwardAct})
        m_list->addAction(a);
    auto *sep = new QAction(this);
    sep->setSeparator(true);
    m_list->addAction(sep);
    m_list->addAction(m_sourceAct);
}

void MainWindow::applyMenuStyle()
{
    const bool button = core().menu_button();
    m_menuButtonAct->setVisible(button);
    menuBar()->setVisible(!button);
}

void MainWindow::restoreState()
{
    restoreGeometry(m_settings->value(QStringLiteral("geometry")).toByteArray());
    QMainWindow::restoreState(m_settings->value(QStringLiteral("windowState")).toByteArray());
    m_hsplit->restoreState(m_settings->value(QStringLiteral("hsplit")).toByteArray());
    m_view->setShowAllHeaders(m_settings->value(QStringLiteral("allHeaders"), false).toBool());
    if (m_settings->contains(QStringLiteral("threaded"))) {
        m_threaded = m_settings->value(QStringLiteral("threaded")).toBool();
        m_threadedAct->setChecked(m_threaded);
    }
    m_allFoldersAct->setChecked(m_settings->value(QStringLiteral("searchAllFolders"), false).toBool());
    if (!m_settings->contains(QStringLiteral("geometry")))
        resize(1280, 820);
    // Replaced by columnWidths.
    m_settings->remove(QStringLiteral("listHeader"));
    m_settings->remove(QStringLiteral("listHeaderWide"));
}

static QString splitterKey(bool wide) { return wide ? QStringLiteral("vsplitWide") : QStringLiteral("vsplit"); }

void MainWindow::saveState()
{
    m_settings->setValue(QStringLiteral("geometry"), saveGeometry());
    m_settings->setValue(QStringLiteral("windowState"), QMainWindow::saveState());
    m_settings->setValue(QStringLiteral("hsplit"), m_hsplit->saveState());
    m_settings->setValue(splitterKey(m_wide), m_vsplit->saveState());
    m_settings->setValue(QStringLiteral("threaded"), m_threaded);
    m_settings->setValue(QStringLiteral("searchAllFolders"), m_allFoldersAct->isChecked());
    m_settings->setValue(QStringLiteral("allHeaders"), m_view->showsAllHeaders());
    saveListPosition();
    m_settings->setValue(QStringLiteral("lastFolderAccount"), m_folder.account);
    m_settings->setValue(QStringLiteral("lastFolder"), m_folder.folder);
}

static QString columnName(MessageListModel::Column c)
{
    using C = MessageListModel::Column;
    switch (c) {
    case C::Flag:
        return QStringLiteral("flag");
    case C::Subject:
        return QStringLiteral("subject");
    case C::From:
        return QStringLiteral("from");
    case C::To:
        return QStringLiteral("to");
    case C::Correspondent:
        return QStringLiteral("correspondent");
    case C::Date:
        return QStringLiteral("date");
    case C::Attachment:
        return QStringLiteral("attachment");
    case C::Size:
        return QStringLiteral("size");
    default:
        return QStringLiteral("unknown");
    }
}

// Per layout, and by name: other columns in the config don't lose the widths.
static QString widthKey(MessageListModel::Column column, bool wide)
{
    return (wide ? QStringLiteral("columnWidthsWide/") : QStringLiteral("columnWidths/")) + columnName(column);
}

void MainWindow::saveColumnWidths()
{
    const auto columns = m_listModel->columns();
    const auto widths = m_header->columns();
    if (columns.size() != widths.size())
        return; // cards
    for (qsizetype i = 0; i < columns.size(); ++i) {
        if (widths[i].fixed || i == m_header->fillColumn())
            continue;
        if (widths[i].width == widths[i].standardWidth)
            m_settings->remove(widthKey(columns[i], m_wide));
        else
            m_settings->setValue(widthKey(columns[i], m_wide), widths[i].width);
    }
}

bool MainWindow::applyListLayout()
{
    using C = MessageListModel::Column;
    const ffi::ListLayout layout = core().list_layout();
    QList<C> columns;
    for (const auto c : layout.columns)
        columns << c;
    const auto order = layout.descending ? Qt::DescendingOrder : Qt::AscendingOrder;
    const bool wide = core().wide_layout();
    if (layout.cards)
        columns = {C::Subject};
    const bool sameColumns = m_layoutApplied && wide == m_wide && layout.cards == m_cards
                             && columns == m_listModel->columns();
    if (sameColumns && layout.sort_by == m_sortBy && order == m_sortOrder)
        return false;

    QHeaderView *h = m_list->header();
    if (!sameColumns) {
        if (m_layoutApplied)
            m_settings->setValue(splitterKey(m_wide), m_vsplit->saveState());
        if (!m_layoutApplied || wide != m_wide) {
            // The saved state has the direction, too: set it last.
            if (!m_vsplit->restoreState(m_settings->value(splitterKey(wide)).toByteArray()))
                m_vsplit->setSizes(wide ? QList<int>{500, 600} : QList<int>{360, 440});
            m_vsplit->setOrientation(wide ? Qt::Horizontal : Qt::Vertical);
            m_wide = wide;
        }
        m_cards = layout.cards;
        m_list->setItemDelegate(m_cards ? m_cardDelegate : m_tableDelegate);
        h->setVisible(!m_cards);
        m_listModel->setColumns(columns);
        if (m_cards) {
            // A hidden header isn't told the width; QHeaderView looks it up.
            m_header->setColumns({}, -1);
            h->setSectionResizeMode(QHeaderView::Stretch);
        } else {
            QList<look::ColumnHeader::Column> widths;
            for (const C c : columns) {
                const bool icon = c == C::Flag || c == C::Attachment;
                const int standard = c == C::Flag ? 22 : icon ? 28 : c == C::Date ? 130 : c == C::Size ? 80 : wide ? 140 : 220;
                // Bounded: the file could say anything.
                const int width = icon ? standard : qBound(48, m_settings->value(widthKey(c, wide), standard).toInt(), 2000);
                widths << look::ColumnHeader::Column{width, standard, icon};
            }
            // The subject takes the remaining space, else the first text.
            qsizetype fill = columns.indexOf(C::Subject);
            for (qsizetype i = 0; fill < 0 && i < widths.size(); ++i)
                if (!widths[i].fixed)
                    fill = i;
            m_header->setColumns(widths, static_cast<int>(qMax(fill, 0)));
        }
    }

    m_sortBy = layout.sort_by;
    m_sortOrder = order;
    m_layoutApplied = true;
    // Only an indicator: the order is set in the config, so clicking a
    // header does nothing.
    const int sortSection = m_listModel->sectionOf(m_sortBy);
    h->setSortIndicatorShown(sortSection >= 0);
    h->setSortIndicator(sortSection, order);
    return true;
}

void MainWindow::closeEvent(QCloseEvent *event)
{
    saveState();
    // Without a tray (it can disappear, too) there would be no way back.
    if (!m_quitting && m_tray && QSystemTrayIcon::isSystemTrayAvailable()) {
        event->ignore();
        setHiddenInTray(true);
        hide();
        return;
    }
    // Composers may stay open; then the window can come back.
    if (m_tray)
        m_tray->hide();
    event->accept();
}

void MainWindow::quit()
{
    m_quitting = true;
    setHiddenInTray(false);
    close();
    // Nothing was closed if the window was in the tray.
    QTimer::singleShot(0, qApp, &quitIfNoWindow);
}

void MainWindow::applyTray()
{
    const bool wanted = core().close_to_tray();
    if (wanted == (m_tray != nullptr))
        return;
    if (!wanted) {
        delete std::exchange(m_tray, nullptr);
        if (isHiddenInTray())
            raiseFromOtherInstance({});
        return;
    }
    m_tray = new TrayIcon(m_profile, this);
    connect(m_tray, &TrayIcon::showRequested, this, [this] { raiseFromOtherInstance({}); });
    connect(m_tray, &TrayIcon::toggleRequested, this, [this] {
        if (isVisible() && !isMinimized() && isActiveWindow())
            close();
        else
            raiseFromOtherInstance({});
    });
    connect(m_tray, &TrayIcon::composeRequested, this, &MainWindow::compose);
    connect(m_tray, &TrayIcon::quitRequested, this, &MainWindow::quit);
    updateTrayUnread();
    m_tray->show();
}

void MainWindow::updateTrayUnread()
{
    if (!m_tray)
        return;
    // As in the accounts' badges: not Junk, Drafts...
    quint32 unread = 0;
    for (int i = 0; i < m_folderModel->rowCount(); ++i)
        unread += m_folderModel->index(i, 0).data(FolderModel::UnreadRole).toUInt();
    m_tray->setUnread(unread);
}

void MainWindow::raiseFromOtherInstance(const QString &activationToken)
{
    // On Wayland, focus may only be taken with a token from the launcher.
    if (!activationToken.isEmpty())
        qputenv("XDG_ACTIVATION_TOKEN", activationToken.toUtf8());
    setWindowState((windowState() & ~Qt::WindowMinimized) | Qt::WindowActive);
    show();
    setHiddenInTray(false);
    m_quitting = false;
    if (m_tray)
        m_tray->show();
    raise();
    activateWindow();
    if (QWindow *w = windowHandle())
        w->requestActivate();
}

// ---------------------------------------------------------------- folders

void MainWindow::refreshFolders()
{
    const FolderId current = m_folder;
    m_folderModel->refresh();
    updateTrayUnread();
    m_folders->expandAll();
    if (!m_initialSelectionDone) {
        const FolderId last{m_settings->value(QStringLiteral("lastFolderAccount")).toString(),
                            m_settings->value(QStringLiteral("lastFolder")).toLongLong()};
        QModelIndex idx = last.account.isEmpty() ? QModelIndex() : m_folderModel->indexOf(last);
        if (!idx.isValid())
            idx = m_folderModel->firstInbox();
        if (idx.isValid()) {
            m_initialSelectionDone = true;
            m_folders->setCurrentIndex(idx);
        }
        return;
    }
    const QModelIndex idx = m_folderModel->indexOf(current);
    if (idx.isValid() && m_folders->currentIndex() != idx) {
        QSignalBlocker block(m_folders->selectionModel());
        m_folders->setCurrentIndex(idx);
    } else if (!idx.isValid() && !current.account.isEmpty()) {
        // The folder disappeared (deleted on the server or config change).
        m_folder = {};
        reopenList();
    }
}

void MainWindow::folderSelected()
{
    const QModelIndex idx = m_folders->currentIndex();
    if (!idx.data(FolderModel::SelectableRole).toBool())
        return;
    const FolderId id = m_folderModel->idAt(idx);
    if (id == m_folder)
        return;
    saveListPosition();
    m_folder = id;
    m_search->blockSignals(true);
    m_search->clear();
    m_search->blockSignals(false);
    reopenList();
    m_list->horizontalScrollBar()->setValue(0);
    m_view->clear();
    restoreListPosition();
    updateActions();
}

static QString positionKey(const FolderId &f)
{
    return QStringLiteral("listPosition/%1/%2").arg(f.account).arg(f.folder);
}

// Stored as "<top message id>,<current message id>,<end|top>": message ids
// rather than rows, so mail arriving in between doesn't shift the position.
void MainWindow::saveListPosition()
{
    // Search results are not a position in the folder.
    if (m_folder.account.isEmpty() || !m_search->text().isEmpty())
        return;
    const QModelIndex top = m_list->indexAt(QPoint(0, 0));
    // A date section header at the top: anchor on the message below it.
    const int topRow = top.isValid() && m_listModel->coreIndex(top.row()) < 0 ? top.row() + 1 : top.row();
    const Key topKey = top.isValid() ? m_listModel->keyAt(topRow) : Key{};
    const Key current = currentKey();
    const QScrollBar *bar = m_list->verticalScrollBar();
    // At the end (newest mail when sorted ascending): stay at the end, so
    // newer mail is in view next time.
    const bool atEnd = bar->maximum() > 0 && bar->value() == bar->maximum();
    m_settings->setValue(positionKey(m_folder), QStringLiteral("%1,%2,%3")
                                                    .arg(topKey.valid() ? topKey.id : 0)
                                                    .arg(current.valid() ? current.id : 0)
                                                    .arg(atEnd ? QStringLiteral("end") : QStringLiteral("top")));
}

void MainWindow::restoreListPosition()
{
    const QStringList saved = m_settings->value(positionKey(m_folder)).toString().split(u',');
    const FolderId folder = m_folder;
    // After the view has laid out the new rows (and, at startup, the window
    // has its real size).
    QTimer::singleShot(0, this, [this, folder, saved] {
        if (folder != m_folder || m_listModel->rowCount() == 0)
            return;
        auto rowOf = [&folder](const QString &id) -> qint64 {
            const qint64 n = id.toLongLong();
            return n > 0 ? core().list_index_of(Key{folder.account, n}.toFfi()) : -1;
        };
        // A clicked notification's message, shown like a click on it.
        const Key show = std::exchange(m_pendingShow, Key{});
        const qint64 showRow = show.account == folder.account ? core().list_index_of(show.toFfi()) : -1;
        if (saved.size() != 3) {
            // Never visited: start where the newest mail is.
            if (m_sortBy == ffi::ListColumn::Date && m_sortOrder == Qt::AscendingOrder)
                m_list->scrollToBottom();
        } else {
            // Show the selected message again without marking it read: it
            // may have been left unread on purpose.
            if (const qint64 row = rowOf(saved[1]); row >= 0 && showRow < 0 && !m_view->currentKey().valid()) {
                selectRow(static_cast<int>(row), false);
                core().open_message(Key{folder.account, saved[1].toLongLong()}.toFfi(), false);
            }
            if (saved[2] == u"end") {
                m_list->scrollToBottom();
            } else if (const qint64 row = rowOf(saved[0]); row >= 0) {
                m_list->scrollTo(m_listModel->index(m_listModel->viewRow(row), 0), QAbstractItemView::PositionAtTop);
            }
        }
        if (showRow >= 0)
            selectRow(static_cast<int>(showRow), true);
    });
}

void MainWindow::showNotifiedMessage(const Key &key, qint64 folder, const QString &activationToken)
{
    raiseFromOtherInstance(activationToken);
    const FolderId id{key.account, folder};
    const QModelIndex idx = m_folderModel->indexOf(id);
    if (!idx.isValid())
        return;
    m_pendingShow = key;
    if (m_folder != id) {
        // folderSelected() reopens the list and restores its position,
        // which then selects m_pendingShow.
        m_folders->setCurrentIndex(idx);
        return;
    }
    // Same folder: a search could hide the message.
    if (!m_search->text().isEmpty()) {
        m_search->blockSignals(true);
        m_search->clear();
        m_search->blockSignals(false);
        reopenList();
    }
    m_pendingShow = {};
    if (const qint64 row = core().list_index_of(key.toFfi()); row >= 0)
        selectRow(static_cast<int>(row), true);
}

void MainWindow::updateListTitle()
{
    const bool filtered = !m_search->text().trimmed().isEmpty() || m_filter.unread || m_filter.flagged
                          || m_filter.attachments;
    m_listTitle->setText(m_folderModel->data(m_folderModel->indexOf(m_folder), Qt::DisplayRole).toString());
    m_list->setEmptyText(m_folder.account.isEmpty() ? QString()
                         : filtered                 ? tr("No matching messages")
                                                    : tr("No messages"));
}

void MainWindow::reopenList()
{
    updateListTitle();
    const QString role = m_folderModel->data(m_folderModel->indexOf(m_folder), FolderModel::FolderRoleName).toString();
    const bool allFolders = m_allFoldersAct->isChecked() && !m_search->text().trimmed().isEmpty();
    const bool outgoing = !allFolders && (role == u"sent" || role == u"drafts");
    m_listModel->open(m_folder.account, m_folder.folder, m_threaded, m_search->text(), allFolders, outgoing, m_filter);
    const Key shown = m_view->currentKey();
    if (shown.valid()) {
        const qint64 row = core().list_index_of(shown.toFfi());
        if (row >= 0)
            selectRow(static_cast<int>(row), false);
    }
    updateActions();
}

// --------------------------------------------------------------- messages

void MainWindow::listChanged(quint32 count)
{
    // Keep the current message selected across the reset; if it's gone
    // (moved or deleted), select the message that took its place.
    const Key current = currentKey();
    const qint64 oldRow = m_listModel->coreIndex(m_list->currentIndex().row());
    const QList<Key> selected = selectedKeys();
    m_listModel->reload(count);
    if (!current.valid())
        return;
    const qint64 row = core().list_index_of(current.toFfi());
    if (row >= 0) {
        selectRow(static_cast<int>(row), false);
        for (const Key &k : selected) {
            const qint64 r = core().list_index_of(k.toFfi());
            if (r >= 0 && k != current)
                m_list->selectionModel()->select(m_listModel->index(m_listModel->viewRow(r), 0),
                                                 QItemSelectionModel::Select | QItemSelectionModel::Rows);
        }
    } else if (count > 0 && oldRow >= 0) {
        selectRow(static_cast<int>(qMin<qint64>(oldRow, count - 1)), true);
    } else {
        m_view->clear();
    }
    updateActions();
}

void MainWindow::selectRow(int row, bool open)
{
    // `row` is a core index; the view also has date section header rows.
    const int column = qMax(0, m_listModel->sectionOf(MessageListModel::Column::Subject));
    const QModelIndex idx = m_listModel->index(m_listModel->viewRow(row), column);
    m_restoring = !open;
    m_list->selectionModel()->setCurrentIndex(idx, QItemSelectionModel::ClearAndSelect | QItemSelectionModel::Rows);
    m_restoring = false;
    m_list->scrollTo(idx);
}

void MainWindow::goToUnread(bool forward)
{
    const qint64 row = core().next_unread(m_listModel->coreIndex(m_list->currentIndex().row()), forward);
    if (row >= 0)
        selectRow(static_cast<int>(row), true);
    else
        statusBar()->showMessage(tr("No unread messages in this list"), 3000);
}

void MainWindow::messageActivated()
{
    updateActions();
    if (m_restoring)
        return;
    const Key key = currentKey();
    if (!key.valid() || key == m_view->currentKey())
        return;
    core().open_message(key.toFfi(), false);
    const Row *r = m_listModel->rowAt(m_list->currentIndex().row());
    if (r && r->unread) {
        const auto keys = toFfi({key});
        core().mark_read(slice(keys), true);
    }
}

void MainWindow::messageLoaded(const std::shared_ptr<ffi::MessageView> &view)
{
    // Ignore late results for messages no longer selected.
    if (Key::from(view->key) != currentKey())
        return;
    m_view->showMessage(view);
}

QList<Key> MainWindow::selectedKeys() const
{
    QList<Key> keys;
    for (const QModelIndex &i : m_list->selectionModel()->selectedRows()) {
        const Key k = m_listModel->keyAt(i.row());
        if (k.valid())
            keys << k;
    }
    return keys;
}

Key MainWindow::currentKey() const
{
    const QModelIndex idx = m_list->currentIndex();
    return idx.isValid() ? m_listModel->keyAt(idx.row()) : Key{};
}

void MainWindow::updateActions()
{
    const bool one = currentKey().valid();
    const bool any = !m_list->selectionModel()->selectedRows().isEmpty();
    for (QAction *a : {m_replyAct, m_replyAllAct, m_forwardAct, m_sourceAct})
        a->setEnabled(one);
    // Only shown where it applies.
    const bool drafts = inDrafts();
    m_editDraftAct->setVisible(drafts);
    m_editDraftAct->setEnabled(drafts && one);
    for (QAction *a : {m_deleteAct, m_markReadAct, m_markUnreadAct, m_flagAct})
        a->setEnabled(any);
    // Archiving needs an `archive` folder pattern for the account.
    bool canArchive = false;
    for (const auto &a : core().accounts())
        if (qs(a.id) == m_folder.account)
            canArchive = a.can_archive;
    m_archiveAct->setEnabled(any && canArchive);
    const QString why = tr("No archive folder configured for this account.\n"
                           "Add for example archive = \"Archive/{year}\" to its account file.");
    m_archiveAct->setToolTip(canArchive || m_folder.account.isEmpty() ? tr("Archive (A)") : why);
    m_archiveShownAct->setEnabled(canArchive);
    m_archiveShownAct->setToolTip(canArchive ? tr("Archive this message") : why);
}

// ---------------------------------------------------------------- actions

QString MainWindow::composeAccount()
{
    if (!m_folder.account.isEmpty())
        return m_folder.account;
    const auto accounts = core().accounts();
    if (accounts.empty()) {
        QMessageBox::information(this, tr("New Message"), tr("No account is configured."));
        return {};
    }
    return qs(accounts[0].id);
}

void MainWindow::compose()
{
    if (const QString account = composeAccount(); !account.isEmpty())
        openDraft(core().new_draft(rs(account)));
}

bool MainWindow::inDrafts() const
{
    // A search in all folders lists drafts among other messages.
    if (const Row *r = m_listModel->rowAt(m_list->currentIndex().row()))
        return r->draft;
    return m_folderModel->data(m_folderModel->indexOf(m_folder), FolderModel::FolderRoleName).toString() == u"drafts";
}

// The composer that has this saved draft open, if any.
static ComposeWindow *composerFor(const Key &draft)
{
    if (!draft.valid())
        return nullptr;
    for (QWidget *w : QApplication::topLevelWidgets())
        if (auto *c = qobject_cast<ComposeWindow *>(w); c && c->draftMessage() == draft)
            return c;
    return nullptr;
}

static void raiseComposer(ComposeWindow *w)
{
    // Hidden: being saved or sent right now.
    if (!w->isVisible())
        return;
    w->raise();
    w->activateWindow();
}

void MainWindow::editDraft()
{
    const Key key = currentKey();
    if (!key.valid())
        return;
    if (auto *open = composerFor(key))
        raiseComposer(open);
    else
        core().edit_draft(key.toFfi());
}

void MainWindow::openDraft(const ffi::Draft &draft)
{
    // Asked for twice before it was loaded.
    if (auto *open = composerFor(Key::from(draft.draft_message)); open && !draft.recovered) {
        core().close_draft(draft.id);
        raiseComposer(open);
        return;
    }
    auto *w = new ComposeWindow(draft);
    w->show();
    w->raise();
    w->activateWindow();
}

void MainWindow::openMailto(const QString &url)
{
    if (const QString account = composeAccount(); !account.isEmpty())
        openDraft(core().mailto_draft(rs(account), rs(url)));
}

void MainWindow::reply(ffi::ReplyMode mode)
{
    const Key key = currentKey();
    if (key.valid())
        core().prepare_reply(key.toFfi(), mode);
}

void MainWindow::viewSource()
{
    const Key key = currentKey();
    const Row *r = m_listModel->rowAt(m_list->currentIndex().row());
    showMessageSource(this, key, r ? r->subject : QString());
}

void MainWindow::editFilters()
{
    for (QWidget *w : QApplication::topLevelWidgets()) {
        if (qobject_cast<SieveWindow *>(w)) {
            w->raise();
            w->activateWindow();
            return;
        }
    }
    QList<std::pair<QString, QString>> accounts;
    for (const auto &a : core().accounts())
        if (a.has_sieve)
            accounts << std::pair{qs(a.id), qs(a.name)};
    if (accounts.isEmpty()) {
        QMessageBox::information(this, tr("Server Filters"),
                                 tr("Filters (Sieve scripts) run on the mail server, if it offers ManageSieve.\n\n"
                                    "To edit them here, add an empty [sieve] section to the account's file."));
        return;
    }
    (new SieveWindow(accounts, m_folder.account))->show();
}

void MainWindow::showAutocrypt()
{
    QList<std::pair<QString, QString>> accounts;
    for (const auto &a : core().accounts())
        if (a.autocrypt)
            accounts << std::pair{qs(a.id), qs(a.name)};
    if (accounts.isEmpty()) {
        QMessageBox::information(this, tr("Autocrypt"),
                                 tr("With Autocrypt, mail programs exchange the keys for encrypted mail by themselves.\n\n"
                                    "To use it, add an empty [autocrypt] section to the account's file."));
        return;
    }
    auto *d = new AutocryptDialog(accounts, m_folder.account, this);
    d->open();
}

void MainWindow::showConfig(const QString &account)
{
    for (QWidget *w : QApplication::topLevelWidgets()) {
        if (auto *c = qobject_cast<ConfigWindow *>(w); c && c->account() == account) {
            c->showNormal();
            c->raise();
            c->activateWindow();
            return;
        }
    }
    QString name;
    for (const auto &a : core().accounts())
        if (qs(a.id) == account)
            name = qs(a.name);
    (new ConfigWindow(account, name))->show();
}

void MainWindow::deleteSelected()
{
    const auto keys = toFfi(selectedKeys());
    if (!keys.empty())
        core().delete_messages(slice(keys));
}

void MainWindow::archiveSelected()
{
    const auto keys = toFfi(selectedKeys());
    if (!keys.empty())
        core().archive_messages(slice(keys));
}

void MainWindow::markRead(bool read)
{
    const auto keys = toFfi(selectedKeys());
    if (!keys.empty())
        core().mark_read(slice(keys), read);
}

void MainWindow::toggleFlag()
{
    const QList<Key> keys = selectedKeys();
    if (keys.isEmpty())
        return;
    // Flag all unless all are flagged already.
    bool allFlagged = true;
    for (const QModelIndex &i : m_list->selectionModel()->selectedRows())
        if (const Row *r = m_listModel->rowAt(i.row()); r && !r->flagged)
            allFlagged = false;
    const auto ffiKeys = toFfi(keys);
    core().mark_flagged(slice(ffiKeys), !allFlagged);
}

// ----------------------------------------------------------------- status

void MainWindow::accountStatus(const QString &account, AccountState state, const QString &text)
{
    QString name = account;
    for (const auto &a : core().accounts())
        if (qs(a.id) == account)
            name = qs(a.name);
    QString s;
    switch (state) {
    case AccountState::Connecting:
        s = tr("%1: connecting…").arg(name);
        break;
    case AccountState::Syncing:
        s = tr("%1: syncing…").arg(name);
        break;
    case AccountState::Online:
        s = QString();
        break;
    case AccountState::Offline:
        s = tr("%1: offline (%2)").arg(name, text);
        break;
    case AccountState::Error:
        s = tr("%1: %2").arg(name, text);
        break;
    case AccountState::SignIn:
        s = tr("%1: sign-in needed").arg(name);
        // Why: not signed in yet, or what the server said.
        m_signInButton->setToolTip(literal(tr("Sign in with your web browser (%1)").arg(text)));
        break;
    }
    // One at a time; the next account follows once this one is done.
    if (state == AccountState::SignIn)
        m_signIn.insert(account, name);
    else if (state != AccountState::Connecting)
        m_signIn.remove(account);
    if (!m_signIn.isEmpty())
        m_signInButton->setText(tr("Sign In to %1").arg(m_signIn.first()));
    m_signInButton->setVisible(!m_signIn.isEmpty());
    if (s.isEmpty())
        m_accountStatus.remove(account);
    else
        m_accountStatus.insert(account, s);
    QStringList all = m_accountStatus.values();
    all.sort();
    m_status->setText(all.isEmpty() ? tr("Up to date") : all.join(QStringLiteral(" · ")));
}

void MainWindow::progress(const QString &account, const QString &folder, quint32 done, quint32 total)
{
    Q_UNUSED(account);
    if (total == 0 || done >= total) {
        m_progress->hide();
        return;
    }
    m_progress->setRange(0, static_cast<int>(total));
    m_progress->setValue(static_cast<int>(done));
    m_progress->setFormat(QStringLiteral("%1 %p%").arg(folder));
    m_progress->setToolTip(literal(tr("%1: %2 of %3").arg(folder).arg(done).arg(total)));
    m_progress->show();
}

void MainWindow::configChanged(const QStringList &issues)
{
    // New columns or sort order: the core sorts when the list is opened.
    if (applyListLayout() && !m_folder.account.isEmpty())
        reopenList();
    applyMenuStyle();
    applyTray();
    m_view->applyColorScheme();
    updateActions();
    m_issues = issues;
    m_issuesButton->setVisible(!issues.isEmpty());
    if (!issues.isEmpty())
        statusBar()->showMessage(tr("The configuration has errors; the last valid configuration stays active."),
                                 10000);
}

void MainWindow::showConfigIssues()
{
    if (m_issues.isEmpty()) {
        QMessageBox::information(this, tr("Configuration"), tr("The configuration has no problems."));
        return;
    }
    QMessageBox box(QMessageBox::Warning, tr("Configuration Problems"),
                    tr("Fix these problems in the configuration files. Changes are picked up automatically."),
                    QMessageBox::Close, this);
    box.setDetailedText(m_issues.join(u'\n'));
    box.exec();
}

} // namespace tern
