// findit — local file search.

#include "backend.h"
#include "theme.h"
#include "translator.h"

#include <LayerShellQt/window.h>

#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QGuiApplication>
#include <QIcon>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QKeySequence>
#include <QLocalServer>
#include <QLocalSocket>
#include <QPointer>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QTemporaryDir>
#include <QTimer>
#include <QUrl>
#include <QVariant>

#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <unistd.h>
#include <vector>

namespace {

struct Launch {
    bool help = false;
    bool version = false;
    bool error = false;
    bool cli = false;
    int cliFirst = 1;
    bool toggle = false;
    bool background = false;
    bool settings = false;
    bool quit = false;
    bool hasQuery = false;
    QString query;
    // Last of --window / --overlay wins. Empty leaves the saved mode.
    QString modeOverride;
    QString errorText;
};

QString appSocketPath()
{
    const QByteArray xdg = qgetenv("XDG_RUNTIME_DIR");
    if (!xdg.isEmpty() && xdg.startsWith('/'))
        return QFile::decodeName(xdg) + QStringLiteral("/findit/app.sock");
    return QStringLiteral("/tmp/findit-%1.sock").arg(static_cast<uint>(::getuid()));
}

bool skipInstanceSocket()
{
    if (!qEnvironmentVariable("OMARCHY_LOOK_SCREENSHOT").isEmpty())
        return true;
    return qEnvironmentVariable("QT_QPA_PLATFORM") == QLatin1String("offscreen");
}

QByteArray commandLine(const QString &cmd, const QString &text = {})
{
    QJsonObject object;
    object.insert(QStringLiteral("cmd"), cmd);
    if (cmd == QLatin1String("query"))
        object.insert(QStringLiteral("text"), text);
    return QJsonDocument(object).toJson(QJsonDocument::Compact) + '\n';
}

// One JSON line to a running instance. A QCoreApplication is enough; creating
// QGuiApplication here aborts when this process has no display.
bool sendToInstance(const QString &path, const QByteArray &payload, bool *connected)
{
    int dummyArgc = 1;
    char name[] = "findit";
    char *dummyArgv[] = {name, nullptr};
    QCoreApplication core(dummyArgc, dummyArgv);
    Q_UNUSED(core);
    QLocalSocket socket;
    socket.connectToServer(path);
    const bool ok = socket.waitForConnected(150);
    if (connected)
        *connected = ok;
    if (!ok || payload.isEmpty())
        return false;
    if (socket.write(payload) != static_cast<qint64>(payload.size()))
        return false;
    socket.flush();
    socket.waitForBytesWritten(200);
    return true;
}

QByteArray peerPayload(const Launch &launch)
{
    if (launch.quit)
        return commandLine(QStringLiteral("quit"));
    if (launch.settings)
        return commandLine(QStringLiteral("settings"));
    if (launch.hasQuery)
        return commandLine(QStringLiteral("query"), launch.query);
    if (launch.toggle)
        return commandLine(QStringLiteral("toggle"));
    if (launch.background)
        return {};
    return commandLine(QStringLiteral("show"));
}

std::string locateCli()
{
    char buf[4096];
    const ssize_t n = ::readlink("/proc/self/exe", buf, sizeof(buf) - 1);
    if (n < 0)
        return {};
    buf[n] = '\0';
    const std::string exe(buf);
    const auto slash = exe.find_last_of('/');
    const std::string dir = slash == std::string::npos ? std::string(".") : exe.substr(0, slash);
    const std::string candidates[] = {
        dir + "/findit-cli",
        dir + "/../lib/findit/findit-cli",
        "/usr/lib/findit/findit-cli",
    };
    for (const std::string &candidate : candidates) {
        if (::access(candidate.c_str(), X_OK) == 0)
            return candidate;
    }
    return {};
}

[[noreturn]] void execCli(const std::string &cli, int argc, char **argv, int first)
{
    std::string mutableCli = cli;
    std::vector<char *> args;
    args.reserve(static_cast<size_t>(argc - first) + 2);
    args.push_back(mutableCli.data());
    for (int i = first; i < argc; ++i)
        args.push_back(argv[i]);
    args.push_back(nullptr);
    ::execvp(args[0], args.data());
    std::perror("findit");
    std::_Exit(127);
}

bool isForwarded(const char *arg)
{
    return std::strcmp(arg, "pick") == 0 || std::strcmp(arg, "status") == 0 || std::strcmp(arg, "snippets") == 0
        || std::strcmp(arg, "link") == 0 || std::strcmp(arg, "origin") == 0;
}

Launch parseLaunch(int argc, char **argv)
{
    Launch launch;
    if (argc < 2)
        return launch;

    if (std::strcmp(argv[1], "--version") == 0 || std::strcmp(argv[1], "-V") == 0) {
        launch.version = true;
        return launch;
    }
    if (std::strcmp(argv[1], "--help") == 0 || std::strcmp(argv[1], "-h") == 0) {
        launch.help = true;
        return launch;
    }
    if (std::strcmp(argv[1], "search") == 0) {
        launch.cli = true;
        launch.cliFirst = 2;
        return launch;
    }
    if (isForwarded(argv[1])) {
        launch.cli = true;
        launch.cliFirst = 1;
        return launch;
    }
    for (int i = 1; i < argc; ++i) {
        if (std::strcmp(argv[i], "--index") == 0) {
            launch.cli = true;
            launch.cliFirst = 1;
            return launch;
        }
    }

    for (int i = 1; i < argc; ++i) {
        const char *arg = argv[i];
        if (std::strcmp(arg, "--toggle") == 0)
            launch.toggle = true;
        else if (std::strcmp(arg, "--background") == 0)
            launch.background = true;
        else if (std::strcmp(arg, "--settings") == 0)
            launch.settings = true;
        else if (std::strcmp(arg, "--window") == 0)
            launch.modeOverride = QStringLiteral("window");
        else if (std::strcmp(arg, "--overlay") == 0)
            launch.modeOverride = QStringLiteral("overlay");
        else if (std::strcmp(arg, "--quit") == 0)
            launch.quit = true;
        else if (std::strcmp(arg, "--query") == 0) {
            if (i + 1 >= argc) {
                launch.error = true;
                launch.errorText = QStringLiteral("findit: --query needs text\n");
                return launch;
            }
            launch.hasQuery = true;
            launch.query = QString::fromUtf8(argv[++i]);
        } else if (std::strcmp(arg, "--version") == 0 || std::strcmp(arg, "-V") == 0) {
            launch.version = true;
            return launch;
        } else if (std::strcmp(arg, "--help") == 0 || std::strcmp(arg, "-h") == 0) {
            launch.help = true;
            return launch;
        } else {
            launch.error = true;
            launch.errorText = QStringLiteral("findit: unknown option '%1'\n").arg(QString::fromUtf8(arg));
            return launch;
        }
    }
    return launch;
}

void printHelp()
{
    std::fputs(
        "findit 0.1.1\n"
        "\n"
        "Usage:\n"
        "  findit [option]\n"
        "  findit search [query...]\n"
        "  findit pick [option] [query...]\n"
        "  findit status\n"
        "  findit snippets <path> <query>\n"
        "  findit link search <query...>\n"
        "  findit link open <path>\n"
        "  findit link reveal <path>\n"
        "  findit origin <path>...\n"
        "  findit --index [option]\n"
        "\n"
        "GUI options:\n"
        "  --toggle       Show the window, or hide it if it is already visible\n"
        "  --background   Start without showing the window\n"
        "  --settings     Open settings\n"
        "  --query TEXT   Show the window and search for TEXT\n"
        "  --window       Open a normal window\n"
        "  --overlay      Open a layer-shell overlay\n"
        "  --quit         Quit a running instance\n"
        "  -h, --help     Show this help\n"
        "  -V, --version  Show the version\n"
        "\n"
        "search, pick, status, snippets, link, origin, and --index run findit-cli\n"
        "without a display. search drops its own name; the others are forwarded\n"
        "with their subcommand.\n",
        stdout);
}

bool writeBytes(const QString &path, const QByteArray &bytes)
{
    QFile file(path);
    return file.open(QIODevice::WriteOnly) && file.write(bytes) == bytes.size();
}

void ensureSocketParent(const QString &path)
{
    const QString dir = QFileInfo(path).absolutePath();
    if (dir == QLatin1String("/tmp"))
        return;
    QDir().mkpath(dir);
    QFile::setPermissions(dir,
                          QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ExeOwner);
}

void ingestCommand(QLocalSocket *client, Backend *backend, const QPointer<QQuickWindow> &window)
{
    QByteArray buf = client->property("buf").toByteArray();
    buf.append(client->readAll());
    const qsizetype nl = buf.indexOf('\n');
    if (nl < 0) {
        if (buf.size() > (qsizetype(1) << 20)) {
            client->deleteLater();
            return;
        }
        client->setProperty("buf", buf);
        return;
    }

    const QJsonDocument doc = QJsonDocument::fromJson(buf.left(nl));
    client->disconnectFromServer();
    client->deleteLater();
    if (!doc.isObject())
        return;

    const QJsonObject obj = doc.object();
    const QString cmd = obj.value(QStringLiteral("cmd")).toString();
    const auto reveal = [&] {
        if (!window)
            return;
        window->show();
        window->raise();
        window->requestActivate();
    };
    if (cmd == QLatin1String("toggle")) {
        if (window && window->isVisible()) {
            if (backend->previewDirty())
                backend->requestClose(QStringLiteral("hide"));
            else
                window->hide();
        } else {
            reveal();
            backend->focusSearch();
        }
    } else if (cmd == QLatin1String("show")) {
        reveal();
        backend->focusSearch();
    } else if (cmd == QLatin1String("query")) {
        reveal();
        backend->showQuery(obj.value(QStringLiteral("text")).toString());
    } else if (cmd == QLatin1String("settings")) {
        reveal();
        backend->openSettings();
    } else if (cmd == QLatin1String("quit")) {
        reveal();
        backend->requestClose(QStringLiteral("quit"));
    }
}

void configureLayerShell(QWindow *window)
{
    LayerShellQt::Window *shell = LayerShellQt::Window::get(window);
    shell->setLayer(LayerShellQt::Window::LayerOverlay);
    shell->setKeyboardInteractivity(LayerShellQt::Window::KeyboardInteractivityExclusive);
    shell->setAnchors(LayerShellQt::Window::AnchorNone);
    shell->setScope(QStringLiteral("findit"));
    shell->setExclusiveZone(-1);
}

} // namespace

int main(int argc, char *argv[])
{
    const Launch launch = parseLaunch(argc, argv);
    if (launch.version) {
        std::fputs("findit 0.1.1\n", stdout);
        return 0;
    }
    if (launch.help) {
        printHelp();
        return 0;
    }
    if (launch.error) {
        std::fputs(launch.errorText.toUtf8().constData(), stderr);
        std::fputs("Try 'findit --help'.\n", stderr);
        return 2;
    }
    if (launch.cli) {
        const std::string cli = locateCli();
        if (cli.empty()) {
            std::fputs("findit: findit-cli not found\n", stderr);
            return 127;
        }
        execCli(cli, argc, argv, launch.cliFirst);
    }

    const QString socketPath = appSocketPath();
    if (!skipInstanceSocket()) {
        bool connected = false;
        const QByteArray payload = peerPayload(launch);
        if (sendToInstance(socketPath, payload, &connected) || (connected && payload.isEmpty()))
            return 0;
        if (launch.quit)
            return 0;
    } else if (launch.quit) {
        return 0;
    }

    QGuiApplication app(argc, argv);
    app.setApplicationName(QStringLiteral("findit"));
    app.setApplicationVersion(QStringLiteral("0.1.1"));
    app.setDesktopFileName(QStringLiteral("findit"));
    app.setWindowIcon(QIcon(QStringLiteral(":/findit.svg")));
    QQuickStyle::setStyle(QStringLiteral("Material"));

    const bool screenshot = !qEnvironmentVariable("OMARCHY_LOOK_SCREENSHOT").isEmpty();
    // Kept alive until process exit so the index is not deleted under the engine.
    std::unique_ptr<QTemporaryDir> shotDir;
    QString shotSettings;
    QString shotSupport;
    if (screenshot) {
        shotDir = std::make_unique<QTemporaryDir>();
        if (!shotDir->isValid()) {
            std::fputs("findit: could not prepare screenshot files\n", stderr);
            return 1;
        }
        shotSupport = shotDir->filePath(QStringLiteral("support"));
        const QString shotFiles = shotDir->filePath(QStringLiteral("files"));
        QDir().mkpath(shotSupport);
        QDir().mkpath(shotFiles);
        if (!writeBytes(shotFiles + QStringLiteral("/Notes.txt"), QByteArrayLiteral("Notes\n"))
            || !writeBytes(shotFiles + QStringLiteral("/Budget.txt"), QByteArrayLiteral("Budget\n"))) {
            std::fputs("findit: could not prepare screenshot files\n", stderr);
            return 1;
        }
        QJsonObject settings;
        settings.insert(QStringLiteral("schemaVersion"), 1);
        settings.insert(QStringLiteral("roots"), QJsonArray{shotFiles});
        // Don't take the user's live-index socket while grabbing a shot.
        settings.insert(QStringLiteral("enableLiveSocket"), false);
        shotSettings = shotDir->filePath(QStringLiteral("settings.json"));
        if (!writeBytes(shotSettings, QJsonDocument(settings).toJson(QJsonDocument::Indented))) {
            std::fputs("findit: could not prepare screenshot files\n", stderr);
            return 1;
        }
    }

    Translator translator;
    app.installTranslator(&translator);
    Theme theme;
    std::unique_ptr<Backend> backend = screenshot
        ? std::make_unique<Backend>(shotSettings, shotSupport, true)
        : std::make_unique<Backend>();

    const bool wantVisible = !launch.background;
    QString effectiveMode = launch.modeOverride.isEmpty() ? backend->windowMode() : launch.modeOverride;
    const bool useLayer = app.platformName().startsWith(QLatin1String("wayland"))
        && effectiveMode == QLatin1String("overlay") && !screenshot;

    QQmlApplicationEngine engine;
    QObject::connect(&translator, &Translator::changed, &engine, &QQmlEngine::retranslate);
    QObject::connect(&translator, &Translator::changed, backend->results(), &ResultModel::reformat);
    engine.rootContext()->setContextProperty(QStringLiteral("backend"), backend.get());
    engine.rootContext()->setContextProperty(QStringLiteral("theme"), &theme);
    engine.rootContext()->setContextProperty(QStringLiteral("translator"), &translator);
    // The layer-shell role has to be set before the first show. Keep the
    // binding false until Window::get has configured the surface.
    engine.rootContext()->setContextProperty(QStringLiteral("launchVisible"), useLayer ? false : wantVisible);
    engine.load(QUrl(QStringLiteral("qrc:/Main.qml")));
    if (engine.rootObjects().isEmpty())
        return 1;
    auto *window = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());
    if (!window)
        return 1;

    backend->preview()->installImageProvider(&engine);
    if (useLayer)
        configureLayerShell(window);
    if (useLayer && wantVisible)
        engine.rootContext()->setContextProperty(QStringLiteral("launchVisible"), true);
    if (wantVisible && !window->isVisible())
        window->show();

    QObject::connect(backend.get(), &Backend::requestHide, window, &QWindow::hide);
    QObject::connect(backend.get(), &Backend::requestQuit, &app, &QCoreApplication::quit);

    // LayerOverlay surfaces sit above normal xdg-toplevel windows such as the
    // xdg-desktop-portal file chooser, and exclusive keyboard focus blocks it.
    // Hide the overlay while a portal pick is open, then restore it on finish.
    auto hiddenForPick = std::make_shared<bool>(false);
    const QPointer<QQuickWindow> pickWindowPtr(window);
    QObject::connect(backend->actions(), &FileActions::pickStarted, window, [pickWindowPtr, hiddenForPick] {
        if (pickWindowPtr && pickWindowPtr->isVisible()) {
            *hiddenForPick = true;
            pickWindowPtr->hide();
        }
    });
    QObject::connect(backend->actions(), &FileActions::pickFinished, window, [pickWindowPtr, hiddenForPick] {
        if (!*hiddenForPick)
            return;
        *hiddenForPick = false;
        if (!pickWindowPtr)
            return;
        pickWindowPtr->show();
        pickWindowPtr->raise();
        pickWindowPtr->requestActivate();
    });

    QLocalServer server;
    if (!skipInstanceSocket()) {
        ensureSocketParent(socketPath);
        QLocalServer::removeServer(socketPath);
        server.setSocketOptions(QLocalServer::UserAccessOption);
        if (server.listen(socketPath)) {
            QFile::setPermissions(socketPath, QFileDevice::ReadOwner | QFileDevice::WriteOwner);
            const QPointer<QQuickWindow> windowPtr(window);
            Backend *backendPtr = backend.get();
            QObject::connect(&server, &QLocalServer::newConnection, &server, [&server, windowPtr, backendPtr] {
                while (QLocalSocket *client = server.nextPendingConnection()) {
                    QObject::connect(client, &QLocalSocket::readyRead, client, [client, windowPtr, backendPtr] {
                        ingestCommand(client, backendPtr, windowPtr);
                    });
                    if (client->bytesAvailable() > 0)
                        ingestCommand(client, backendPtr, windowPtr);
                }
            });
        }
    }

    if (launch.hasQuery)
        backend->showQuery(launch.query);
    if (launch.settings)
        backend->openSettings();

    // `omarchy agent look app` runs the app offscreen with these set, to see
    // the window without a display: size it to OMARCHY_LOOK_SIZE when given,
    // press the keys in OMARCHY_LOOK_KEYS through the window's Shortcuts,
    // save it once it has settled, and quit.
    if (const QString shot = qEnvironmentVariable("OMARCHY_LOOK_SCREENSHOT"); !shot.isEmpty()) {
        const QStringList size = qEnvironmentVariable("OMARCHY_LOOK_SIZE").split('x');
        if (auto *shotWindow = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());
            shotWindow && size.size() == 2)
            shotWindow->resize(size[0].toInt(), size[1].toInt());
        const QStringList keys = qEnvironmentVariable("OMARCHY_LOOK_KEYS").split(' ', Qt::SkipEmptyParts);
        for (qsizetype i = 0; i < keys.size(); ++i) {
            QTimer::singleShot(800 + int(i) * 300, &app, [&engine, key = QKeySequence(keys[i])] {
                for (QObject *shortcut : engine.rootObjects().constFirst()->findChildren<QObject *>()) {
                    if (qstrcmp(shortcut->metaObject()->className(), "QQuickShortcut") == 0
                        && shortcut->property("enabled").toBool()
                        && QKeySequence(shortcut->property("sequence").toString()) == key) {
                        QMetaObject::invokeMethod(shortcut, "activated");
                        break;
                    }
                }
            });
        }
        const int delay = qEnvironmentVariableIsSet("OMARCHY_LOOK_DELAY_MS")
            ? qEnvironmentVariableIntValue("OMARCHY_LOOK_DELAY_MS")
            : 1500;
        QTimer::singleShot(800 + int(keys.size()) * 300 + delay, &app, [&engine, shot] {
            if (auto *shotWindow = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst()))
                shotWindow->grabWindow().save(shot);
            QCoreApplication::quit();
        });
    }

    return app.exec();
}
