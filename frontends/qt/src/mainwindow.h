// Three panes: folder tree → message list → message view (§10).
#pragma once

#include "core.h"
#include "foldermodel.h"

#include <QHash>
#include <QMainWindow>
#include <QMap>

class QAbstractItemDelegate;
class QHBoxLayout;
class QLabel;
class QLineEdit;
class QProgressBar;
class QSettings;
class QSplitter;
class QTimer;
class QToolButton;

namespace tern {

class MessageListModel;
class MessageView;
class TrayIcon;
namespace look {
class ColumnHeader;
class RowView;
}

class MainWindow : public QMainWindow {
    Q_OBJECT
public:
    explicit MainWindow(const QString &profile, QWidget *parent = nullptr);
    ~MainWindow() override;

    void raiseFromOtherInstance(const QString &activationToken);
    // A new-mail notification was clicked: show that message in its folder.
    void showNotifiedMessage(const Key &key, qint64 folder, const QString &activationToken);
    // Open a composer for a (percent-encoded) mailto: link.
    void openMailto(const QString &url);

protected:
    void closeEvent(QCloseEvent *event) override;

private:
    void createActions();
    void restoreState();
    void saveState();
    // Columns and sort indicator from the config; true if anything changed.
    bool applyListLayout();
    // Menu bar, or a button in the toolbar (`[ui] menu`).
    void applyMenuStyle();
    // The tray icon (`[ui] close_to_tray`).
    void applyTray();
    void updateTrayUnread();
    // Closes the window even if closing would only hide it.
    void quit();
    void saveColumnWidths();

    void refreshFolders();
    void folderSelected();
    void reopenList();
    // The folder shown, and what an empty list says.
    void updateListTitle();
    // Per folder: scroll position and selected message, across restarts.
    void saveListPosition();
    void restoreListPosition();
    void listChanged(quint32 count);
    // Open the next or previous unread message of the list.
    void goToUnread(bool forward);
    void messageActivated();
    void messageLoaded(const std::shared_ptr<ffi::MessageView> &view);
    void updateActions();

    QList<Key> selectedKeys() const;
    Key currentKey() const;
    // `row` is a core index (as from list_index_of), not a view row.
    void selectRow(int row, bool open);

    // Account to write from: the current folder's, else the first. Empty (and
    // the user is told) if there is none.
    QString composeAccount();
    void compose();
    void reply(ffi::ReplyMode mode);
    void deleteSelected();
    void archiveSelected();
    void markRead(bool read);
    void toggleFlag();
    void viewSource();
    void editFilters();
    void showAutocrypt();
    // The config file of an account, or the global ones if it is empty.
    void showConfig(const QString &account);
    // Open the selected message of a Drafts folder in the composer.
    void editDraft();
    bool inDrafts() const;
    void openDraft(const ffi::Draft &draft);

    void accountStatus(const QString &account, AccountState state, const QString &text);
    void progress(const QString &account, const QString &folder, quint32 done, quint32 total);
    void configChanged(const QStringList &issues);
    void showConfigIssues();

    QString m_profile;
    QSettings *m_settings = nullptr;

    FolderModel *m_folderModel = nullptr;
    look::RowView *m_folders = nullptr;
    MessageListModel *m_listModel = nullptr;
    look::RowView *m_list = nullptr;
    look::ColumnHeader *m_header = nullptr;
    QWidget *m_listPane = nullptr;
    QHBoxLayout *m_listBar = nullptr;
    QLabel *m_listTitle = nullptr;
    MessageView *m_view = nullptr;
    QSplitter *m_hsplit = nullptr;
    QSplitter *m_vsplit = nullptr;
    QLineEdit *m_search = nullptr;
    QTimer *m_searchTimer = nullptr;

    QLabel *m_status = nullptr;
    QProgressBar *m_progress = nullptr;
    QToolButton *m_issuesButton = nullptr;
    QToolButton *m_signInButton = nullptr;
    QStringList m_issues;
    QHash<QString, QString> m_accountStatus;
    // Accounts that wait for the user to sign in: id → name.
    QMap<QString, QString> m_signIn;

    FolderId m_folder;
    bool m_threaded = true;
    // Quick filters (session only).
    ffi::ListFilter m_filter{false, false, false};
    bool m_initialSelectionDone = false;
    bool m_restoring = false;
    // Message to select once the list of its folder is open (notification).
    Key m_pendingShow;
    bool m_layoutApplied = false;
    // `[ui] layout`: the message beside the list.
    bool m_wide = false;
    // `[ui.message_list] style`: two lines per message instead of columns.
    bool m_cards = false;
    QAbstractItemDelegate *m_tableDelegate = nullptr;
    QAbstractItemDelegate *m_cardDelegate = nullptr;
    ffi::ListColumn m_sortBy = ffi::ListColumn::Date;
    Qt::SortOrder m_sortOrder = Qt::DescendingOrder;

    TrayIcon *m_tray = nullptr;
    bool m_quitting = false;

    QAction *m_editDraftAct = nullptr;
    QAction *m_replyAct = nullptr;
    QAction *m_replyAllAct = nullptr;
    QAction *m_forwardAct = nullptr;
    QAction *m_deleteAct = nullptr;
    QAction *m_archiveAct = nullptr;
    // In the message: for the message shown.
    QAction *m_archiveShownAct = nullptr;
    QAction *m_markReadAct = nullptr;
    QAction *m_markUnreadAct = nullptr;
    QAction *m_flagAct = nullptr;
    QAction *m_threadedAct = nullptr;
    QAction *m_sourceAct = nullptr;
    QAction *m_filtersAct = nullptr;
    QAction *m_autocryptAct = nullptr;
    QAction *m_menuButtonAct = nullptr;
    // Searches cover all folders of the account.
    QAction *m_allFoldersAct = nullptr;
};

} // namespace tern
