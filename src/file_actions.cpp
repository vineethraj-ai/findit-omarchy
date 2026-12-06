#include "file_actions.h"

#include "engine_bridge.h"

#include <QClipboard>
#include <QCoreApplication>
#include <QDBusArgument>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusObjectPath>
#include <QDBusPendingCallWatcher>
#include <QDBusPendingReply>
#include <QFile>
#include <QFileInfo>
#include <QGuiApplication>
#include <QPointer>
#include <QProcess>
#include <QRandomGenerator>
#include <QStandardPaths>
#include <QUrl>
#include <QVariantMap>

#include <functional>

namespace {

constexpr int kMaxUndo = 20;

void setClipboardText(const QString &text)
{
    auto *gui = qobject_cast<QGuiApplication *>(QCoreApplication::instance());
    if (!gui)
        return;
    if (QClipboard *clipboard = gui->clipboard())
        clipboard->setText(text);
}

QStringList urisFromResults(const QVariantMap &results)
{
    const QVariant value = results.value(QStringLiteral("uris"));
    if (value.userType() == qMetaTypeId<QDBusArgument>()) {
        QDBusArgument argument = value.value<QDBusArgument>();
        QStringList uris;
        argument.beginArray();
        while (!argument.atEnd()) {
            QString uri;
            argument >> uri;
            uris.append(uri);
        }
        argument.endArray();
        return uris;
    }
    return value.toStringList();
}

QString localPathFromUri(const QString &uri)
{
    const QUrl encoded = QUrl::fromEncoded(uri.toUtf8());
    if (encoded.isLocalFile())
        return encoded.toLocalFile();
    const QUrl parsed(uri);
    if (parsed.isLocalFile())
        return parsed.toLocalFile();
    return {};
}

class FinditPortalResponseHub : public QObject
{
    Q_OBJECT
public:
    FinditPortalResponseHub(const QString &objectPath, std::function<void(uint, QVariantMap)> handler,
                            QObject *parent)
        : QObject(parent)
        , m_path(objectPath)
        , m_handler(std::move(handler))
    {
        subscribe(m_path);
    }

    ~FinditPortalResponseHub() override { unsubscribe(m_path); }

    void retarget(const QString &objectPath)
    {
        if (objectPath.isEmpty() || objectPath == m_path || !m_handler)
            return;
        unsubscribe(m_path);
        m_path = objectPath;
        subscribe(m_path);
    }

public slots:
    void onResponse(uint response, const QVariantMap &results)
    {
        if (!m_handler)
            return;
        auto handler = std::move(m_handler);
        m_handler = nullptr;
        handler(response, results);
        deleteLater();
    }

private:
    void subscribe(const QString &objectPath)
    {
        QDBusConnection::sessionBus().connect(QStringLiteral("org.freedesktop.portal.Desktop"), objectPath,
                                              QStringLiteral("org.freedesktop.portal.Request"),
                                              QStringLiteral("Response"), this, SLOT(onResponse(uint,QVariantMap)));
    }

    void unsubscribe(const QString &objectPath)
    {
        QDBusConnection::sessionBus().disconnect(QStringLiteral("org.freedesktop.portal.Desktop"), objectPath,
                                                 QStringLiteral("org.freedesktop.portal.Request"),
                                                 QStringLiteral("Response"), this,
                                                 SLOT(onResponse(uint,QVariantMap)));
    }

    QString m_path;
    std::function<void(uint, QVariantMap)> m_handler;
};

} // namespace

FileActions::FileActions(QObject *parent)
    : QObject(parent)
{
}

void FileActions::setEngine(EngineBridge *engine)
{
    m_engine = engine;
}

void FileActions::setFilePicker(std::unique_ptr<FilePicker> picker)
{
    m_picker = std::move(picker);
}

void FileActions::openFile(const QString &path)
{
    if (m_engine)
        m_engine->recordOpen(path);
    QProcess::startDetached(QStringLiteral("xdg-open"), {path});
}

void FileActions::openInEditor(const QString &path)
{
    if (m_engine)
        m_engine->recordOpen(path);
    const QString omarchy = QStandardPaths::findExecutable(QStringLiteral("omarchy-launch-editor"));
    if (!omarchy.isEmpty()) {
        QProcess::startDetached(omarchy, {path});
        return;
    }
    const QString editor = qEnvironmentVariable("EDITOR");
    if (!editor.isEmpty()) {
        QStringList command = QProcess::splitCommand(editor);
        if (!command.isEmpty()) {
            command.append(path);
            QProcess::startDetached(QStringLiteral("xdg-terminal-exec"), command);
            return;
        }
    }
    QProcess::startDetached(QStringLiteral("xdg-open"), {path});
}

void FileActions::revealInFileManager(const QString &path)
{
    const QString absolute = QFileInfo(path).absoluteFilePath();
    const QString url = QUrl::fromLocalFile(absolute).toString(QUrl::FullyEncoded);
    QDBusMessage message = QDBusMessage::createMethodCall(QStringLiteral("org.freedesktop.FileManager1"),
                                                          QStringLiteral("/org/freedesktop/FileManager1"),
                                                          QStringLiteral("org.freedesktop.FileManager1"),
                                                          QStringLiteral("ShowItems"));
    message << QStringList{url} << QString();
    auto *watcher = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(message), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this, [absolute](QDBusPendingCallWatcher *call) {
        const QDBusPendingReply<void> reply = *call;
        call->deleteLater();
        if (reply.isError()) {
            const QString parent = QFileInfo(absolute).absolutePath();
            QProcess::startDetached(QStringLiteral("xdg-open"), {parent});
        }
    });
}

void FileActions::copyPath(const QString &path)
{
    setClipboardText(path);
    setToast(tr("Copied path"));
}

void FileActions::copyText(const QString &text)
{
    setClipboardText(text);
}

bool FileActions::moveToTrash(const QString &path)
{
    const QString original = QFileInfo(path).absoluteFilePath();
    if (original.isEmpty() || path.isEmpty()) {
        setToast(QStringLiteral("Could not move to Trash"));
        return false;
    }
    QString trashPath;
    if (!QFile::moveToTrash(original, &trashPath)) {
        setToast(QStringLiteral("Could not move to Trash"));
        return false;
    }
    const bool couldUndo = !m_undo.isEmpty();
    TrashItem item;
    item.originalPath = original;
    item.trashPath = trashPath;
    m_undo.append(item);
    while (m_undo.size() > kMaxUndo)
        m_undo.removeFirst();
    if (!couldUndo)
        emit canUndoTrashChanged();
    setToast(tr("Moved to Trash — Ctrl+Z to undo"));
    return true;
}

bool FileActions::undoTrash()
{
    if (m_undo.isEmpty())
        return false;
    const TrashItem item = m_undo.takeLast();
    if (QFileInfo::exists(item.originalPath)) {
        if (m_undo.isEmpty())
            emit canUndoTrashChanged();
        setToast(QStringLiteral("Original path already exists"));
        return false;
    }
    QFile trash(item.trashPath);
    if (!trash.rename(item.originalPath)) {
        m_undo.append(item);
        const QString reason = trash.errorString();
        setToast(reason.isEmpty() ? QStringLiteral("Could not restore from Trash") : reason);
        return false;
    }
    if (m_undo.isEmpty())
        emit canUndoTrashChanged();
    setToast(QStringLiteral("Restored from Trash"));
    return true;
}

void FileActions::pickDirectory()
{
    QPointer<FileActions> self(this);
    emit pickStarted();
    auto deliver = [self](const QString &path, const QString &error) {
        if (!self)
            return;
        if (!error.isEmpty())
            emit self->pickFailed(error);
        else if (!path.isEmpty())
            emit self->directoryPicked(path);
        emit self->pickFinished();
    };

    if (m_picker) {
        m_picker->pickDirectory(deliver);
        return;
    }

    QDBusConnection bus = QDBusConnection::sessionBus();
    if (!bus.isConnected()) {
        deliver({}, QStringLiteral("File chooser portal is not available"));
        return;
    }
    QDBusMessage probe = QDBusMessage::createMethodCall(QStringLiteral("org.freedesktop.DBus"),
                                                        QStringLiteral("/org/freedesktop/DBus"),
                                                        QStringLiteral("org.freedesktop.DBus"),
                                                        QStringLiteral("NameHasOwner"));
    probe << QStringLiteral("org.freedesktop.portal.Desktop");
    const QDBusMessage probeReply = bus.call(probe, QDBus::Block, 500);
    const bool owned = probeReply.type() == QDBusMessage::ReplyMessage && !probeReply.arguments().isEmpty()
        && probeReply.arguments().constFirst().toBool();
    if (!owned) {
        deliver({}, QStringLiteral("File chooser portal is not available"));
        return;
    }

    QString sender = bus.baseService();
    if (sender.startsWith(QLatin1Char(':')))
        sender.remove(0, 1);
    sender.replace(QLatin1Char('.'), QLatin1Char('_'));
    const QString token = QStringLiteral("findit%1").arg(QRandomGenerator::global()->generate());
    const QString requestPath =
        QStringLiteral("/org/freedesktop/portal/desktop/request/%1/%2").arg(sender, token);

    // Shared so the OpenFile reply and the Response signal cannot both finish the pick.
    auto once = std::make_shared<bool>(false);
    auto finish = [deliver, once](const QString &path, const QString &error) {
        if (*once)
            return;
        *once = true;
        deliver(path, error);
    };

    auto *hub = new FinditPortalResponseHub(
        requestPath,
        [finish](uint response, const QVariantMap &results) {
            if (response == 1) {
                finish({}, {});
                return;
            }
            if (response != 0) {
                finish({}, QStringLiteral("Could not choose a folder"));
                return;
            }
            const QStringList uris = urisFromResults(results);
            if (uris.isEmpty()) {
                finish({}, QStringLiteral("No folder was selected"));
                return;
            }
            const QString path = localPathFromUri(uris.constFirst());
            if (path.isEmpty())
                finish({}, QStringLiteral("No local folder was selected"));
            else
                finish(path, {});
        },
        this);

    QVariantMap options;
    options.insert(QStringLiteral("handle_token"), token);
    options.insert(QStringLiteral("directory"), true);
    options.insert(QStringLiteral("multiple"), false);
    QDBusMessage message = QDBusMessage::createMethodCall(QStringLiteral("org.freedesktop.portal.Desktop"),
                                                          QStringLiteral("/org/freedesktop/portal/desktop"),
                                                          QStringLiteral("org.freedesktop.portal.FileChooser"),
                                                          QStringLiteral("OpenFile"));
    message << QString() << QStringLiteral("Choose folder") << options;

    QPointer<FinditPortalResponseHub> hubPtr(hub);
    auto *watcher = new QDBusPendingCallWatcher(bus.asyncCall(message), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this,
            [finish, hubPtr](QDBusPendingCallWatcher *call) {
                const QDBusPendingReply<QDBusObjectPath> reply = *call;
                call->deleteLater();
                if (reply.isError()) {
                    finish({}, QStringLiteral("File chooser portal is not available"));
                    if (hubPtr)
                        hubPtr->deleteLater();
                    return;
                }
                if (hubPtr)
                    hubPtr->retarget(reply.value().path());
            });
}

void FileActions::setToast(const QString &message)
{
    m_toast = message;
    emit toastChanged();
    emit toastMessage(message);
}

#include "file_actions.moc"
