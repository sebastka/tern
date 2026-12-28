#include "composewindow.h"
#include "core.h"
#include "look.h"
#include "mainwindow.h"
#include "messageview.h"
#include "profilepicker.h"

#include <QApplication>
#include <QCommandLineParser>
#include <QDir>
#include <QIcon>
#include <QLocale>
#include <QMessageBox>

#include <algorithm>
#include <utility>

using namespace tern;

// Chromium flags for QtWebEngine, merged into QTWEBENGINE_CHROMIUM_FLAGS
// (flags the user set there are kept).
static void setChromiumFlags(const tern::ffi::StartupSettings &settings)
{
    QByteArrayList flags = qgetenv("QTWEBENGINE_CHROMIUM_FLAGS").split(' ');
    flags.removeAll(QByteArray());
    auto has = [&](const QByteArray &name) {
        return std::ranges::any_of(flags, [&](const QByteArray &f) { return f.startsWith(name); });
    };
    // Fedora installs a placeholder Widevine (DRM) plugin that QtWebEngine
    // tries to load at startup ("Unable to load CDM … file too short"). Tern
    // never plays DRM content: point the probe at a path that doesn't exist.
    if (!has("--widevine-path"))
        flags << "--widevine-path=/nonexistent/tern-no-drm";
    // [memory] spare_renderer = false: no renderer process kept in reserve.
    if (!settings.spare_renderer) {
        const QByteArray feature = "SpareRendererForSitePerProcess";
        auto it = std::ranges::find_if(flags, [](const QByteArray &f) { return f.startsWith("--disable-features="); });
        if (it == flags.end())
            flags << "--disable-features=" + feature;
        else if (!it->contains(feature))
            *it += "," + feature;
    }
    qputenv("QTWEBENGINE_CHROMIUM_FLAGS", flags.join(' '));
}

// `tern export`: no window, so it also works without a desktop session.
static int exportMail(int argc, char *argv[])
{
    QCoreApplication app(argc, argv);
    QCoreApplication::setApplicationName(QStringLiteral("tern"));
    QCoreApplication::setApplicationVersion(QStringLiteral(TERN_VERSION));
    QCommandLineParser parser;
    parser.setApplicationDescription(
        QStringLiteral("Copies the downloaded mail to <directory>/<account>/. The directory must be empty or new.\n"
                       "Encrypted mail stays encrypted. Exit code: 0 all exported, 1 some messages aren't downloaded "
                       "yet, 2 error."));
    parser.addHelpOption();
    const QCommandLineOption maildir(QStringLiteral("maildir"), QStringLiteral("One Maildir per folder."));
    const QCommandLineOption mbox(QStringLiteral("mbox"), QStringLiteral("One mbox file (mboxrd) per folder."));
    const QCommandLineOption profile({QStringLiteral("p"), QStringLiteral("profile")},
                                     QStringLiteral("The profile to export, if there are several."),
                                     QStringLiteral("name"));
    const QCommandLineOption account({QStringLiteral("a"), QStringLiteral("account")},
                                     QStringLiteral("Only this account (its file name without .toml). Can be repeated."),
                                     QStringLiteral("id"));
    parser.addOptions({maildir, mbox, profile, account});
    parser.addPositionalArgument(QStringLiteral("export"), QString(), QStringLiteral("export"));
    parser.addPositionalArgument(QStringLiteral("directory"), QStringLiteral("Where to write."),
                                 QStringLiteral("(--maildir | --mbox) <directory>"));
    parser.process(app);
    const QStringList args = parser.positionalArguments();
    if (args.size() != 2 || parser.isSet(maildir) == parser.isSet(mbox)) {
        qCritical("tern export: give one directory and either --maildir or --mbox (see tern export --help)");
        return 2;
    }
    ffi::ExportOptions options{};
    options.profile = rs(parser.value(profile));
    for (const QString &a : parser.values(account))
        options.accounts.push_back(rs(a));
    options.maildir = parser.isSet(maildir);
    options.target = rs(args.at(1));
    return ffi::export_mail(options);
}

int main(int argc, char *argv[])
{
    if (argc > 1 && qstrcmp(argv[1], "export") == 0)
        return exportMail(argc, argv);

    // Both must happen before the QApplication exists.
    setChromiumFlags(tern::ffi::startup_settings());
    registerUrlScheme();

    QApplication app(argc, argv);
    QApplication::setApplicationName(QStringLiteral("tern"));
    QApplication::setApplicationDisplayName(QStringLiteral("Tern"));
    QApplication::setApplicationVersion(QStringLiteral(TERN_VERSION));
    QApplication::setDesktopFileName(QStringLiteral("fr.karlsen.Tern"));
    tern::look::installIcons();
    // Installed icon if the theme has it, else the embedded copy.
    QApplication::setWindowIcon(QIcon::fromTheme(QStringLiteral("fr.karlsen.Tern"),
                                                 QIcon(QStringLiteral(":/icons/fr.karlsen.Tern.svg"))));

    QCommandLineParser parser;
    parser.setApplicationDescription(QStringLiteral("Tern mail client\n\n"
                                                    "tern export --help: copy your mail to Maildir or mbox."));
    parser.addHelpOption();
    parser.addVersionOption();
    QCommandLineOption profileOpt(QStringList{QStringLiteral("p"), QStringLiteral("profile")},
                                  QStringLiteral("Open <name> without asking."), QStringLiteral("name"));
    parser.addOption(profileOpt);
    parser.addPositionalArgument(QStringLiteral("mailto"), QStringLiteral("Write to a mailto: link."),
                                 QStringLiteral("[mailto:…]"));
    parser.process(app);
    const QString mailto = parser.positionalArguments().value(0);
    if (!mailto.isEmpty() && !mailto.startsWith(u"mailto:", Qt::CaseInsensitive)) {
        qCritical("tern: not a mailto: link: %s", qUtf8Printable(mailto));
        return 2;
    }
    const QString token = qEnvironmentVariable("XDG_ACTIVATION_TOKEN");

    // The bridge must outlive the core: core events are queued to it until
    // Core::shutdown() returns.
    EventBridge bridge;
    Core::init(&bridge);
    struct Shutdown {
        ~Shutdown() { Core::shutdown(); }
    } shutdown;
    core().set_week_start(static_cast<quint8>(QLocale().firstDayOfWeek()));

    const auto info = core().startup_info(rs(parser.value(profileOpt)));
    const QStringList profiles = qsl(info.profiles);
    if (!info.issues.empty())
        QMessageBox::warning(nullptr, QStringLiteral("Tern"),
                             QObject::tr("Problems in tern.toml:\n\n%1").arg(qsl(info.issues).join(u'\n')));
    if (profiles.isEmpty()) {
        QMessageBox::information(nullptr, QStringLiteral("Tern"),
                                 QObject::tr("No profile is configured yet.\n\nCreate one in "
                                             "~/.config/tern/profiles/<name>/accounts/<account>.toml "
                                             "(see the documentation) and start Tern again."));
        return 1;
    }

    QString profile = qs(info.auto_profile);
    if (!mailto.isEmpty()) {
        // Prefer a running Tern: for the profile that would open, else (when
        // it would ask) for any, the last used one first.
        QStringList running{profile};
        if (profile.isEmpty()) {
            running = profiles;
            const QString last = qs(core().last_profile());
            if (running.removeOne(last))
                running.prepend(last);
        }
        for (const QString &p : std::as_const(running))
            if (core().compose_existing(rs(p), rs(mailto), rs(token)))
                return 0;
    }
    if (profile.isEmpty()) {
        ProfilePicker picker(profiles, qs(core().last_profile()));
        if (picker.exec() != QDialog::Accepted || picker.selected().isEmpty())
            return 0;
        profile = picker.selected();
    }

    const auto opened = core().open_profile(rs(profile));
    if (!opened.ok) {
        if (opened.already_running) {
            // Single instance per profile: hand over to the running one.
            if (mailto.isEmpty() ? core().raise_existing(rs(profile), rs(token))
                                 : core().compose_existing(rs(profile), rs(mailto), rs(token)))
                return 0;
        }
        QMessageBox::critical(nullptr, QStringLiteral("Tern"), qs(opened.message));
        return 1;
    }
    quitWithLastWindow();
    MainWindow window(profile);
    window.show();
    if (!mailto.isEmpty())
        window.openMailto(mailto);
    const int rc = app.exec();
    core().close_profile();
    // Attachments opened during this session (see MessageView).
    QDir(openedAttachmentsDir()).removeRecursively();
    return rc;
}
