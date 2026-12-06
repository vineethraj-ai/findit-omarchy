#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QFileInfo>
#include <QGuiApplication>
#include <QImage>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QtTest>

#include "backend.h"
#include "engine_bridge.h"
#include "file_actions.h"
#include "preview_provider.h"
#include "settings_store.h"

namespace {

bool writeBytes(const QString &path, const QByteArray &contents) {
    QFile file(path);
    return file.open(QIODevice::WriteOnly) && file.write(contents) == contents.size();
}

bool writeEngineSettings(const QString &path, const QString &root, bool liveSocket) {
    QJsonArray roots;
    roots.append(root);
    QJsonObject object;
    object.insert(QStringLiteral("schemaVersion"), 1);
    object.insert(QStringLiteral("roots"), roots);
    object.insert(QStringLiteral("excludeNames"), QJsonArray());
    object.insert(QStringLiteral("excludePaths"), QJsonArray());
    object.insert(QStringLiteral("indexHidden"), QJsonValue(false));
    object.insert(QStringLiteral("indexContent"), QJsonValue(true));
    object.insert(QStringLiteral("contentMaxBytes"), 2097152);
    object.insert(QStringLiteral("indexTags"), QJsonValue(true));
    object.insert(QStringLiteral("keepOfflineVolumes"), QJsonValue(true));
    object.insert(QStringLiteral("maxResults"), 100);
    object.insert(QStringLiteral("windowMode"), QStringLiteral("overlay"));
    object.insert(QStringLiteral("residentMode"), QJsonValue(false));
    object.insert(QStringLiteral("enableLiveSocket"), QJsonValue(liveSocket));
    return writeBytes(path, QJsonDocument(object).toJson(QJsonDocument::Indented));
}

bool hitsContainFile(const QSignalSpy &spy, const QString &fileName) {
    for (const QList<QVariant> &args : spy) {
        if (args.isEmpty())
            continue;
        const SearchBatch batch = args.at(0).value<SearchBatch>();
        for (const SearchHit &hit : batch.hits) {
            if (hit.basename == fileName || QFileInfo(hit.path).fileName() == fileName)
                return true;
        }
    }
    return false;
}

} // namespace

class BackendTests : public QObject {
    Q_OBJECT

private slots:
    void settingsRejectsRoot() {
        QTemporaryDir config;
        QVERIFY(config.isValid());
        const QString settingsPath = config.filePath(QStringLiteral("settings.json"));
        QJsonArray roots;
        roots.append(QStringLiteral("/tmp"));
        QJsonObject object;
        object.insert(QStringLiteral("schemaVersion"), 1);
        object.insert(QStringLiteral("roots"), roots);
        object.insert(QStringLiteral("excludeNames"), QJsonArray());
        object.insert(QStringLiteral("excludePaths"), QJsonArray());
        object.insert(QStringLiteral("indexHidden"), QJsonValue(false));
        object.insert(QStringLiteral("indexContent"), QJsonValue(false));
        object.insert(QStringLiteral("maxResults"), 10);
        object.insert(QStringLiteral("windowMode"), QStringLiteral("overlay"));
        object.insert(QStringLiteral("enableLiveSocket"), QJsonValue(false));
        QVERIFY(writeBytes(settingsPath, QJsonDocument(object).toJson(QJsonDocument::Indented)));

        SettingsStore store(settingsPath);
        QCOMPARE(store.roots(), QStringList({QStringLiteral("/tmp")}));
        QVERIFY(!store.addRoot(QStringLiteral("/")));
        QVERIFY(store.validationError().contains(QStringLiteral("The filesystem root is not a search root")));
        QVERIFY(!store.addRoot(QStringLiteral("/proc")));
        QVERIFY(!store.roots().contains(QStringLiteral("/")));
        QVERIFY(!store.roots().contains(QStringLiteral("/proc")));

        QTemporaryDir added;
        QVERIFY(added.isValid());
        QVERIFY(store.addRoot(added.path()));
        QVERIFY(store.save());
        QVERIFY(QFileInfo::exists(store.path()));
        QFile saved(store.path());
        QVERIFY(saved.open(QIODevice::ReadOnly));
        QJsonParseError parseError;
        const QJsonDocument document = QJsonDocument::fromJson(saved.readAll(), &parseError);
        saved.close();
        QCOMPARE(parseError.error, QJsonParseError::NoError);
        QVERIFY(document.isObject());

        SettingsStore again(settingsPath);
        QCOMPARE(again.roots(), QStringList({QStringLiteral("/tmp"), added.path()}));
    }

    void settingsRoundTrip() {
        QTemporaryDir config;
        QVERIFY(config.isValid());
        const QString path = config.filePath(QStringLiteral("settings.json"));
        QJsonArray roots;
        roots.append(QStringLiteral("/tmp"));
        QJsonObject object;
        object.insert(QStringLiteral("schemaVersion"), 1);
        object.insert(QStringLiteral("roots"), roots);
        object.insert(QStringLiteral("excludeNames"), QJsonArray{QStringLiteral("old")});
        object.insert(QStringLiteral("indexHidden"), QJsonValue(false));
        object.insert(QStringLiteral("maxResults"), 100);
        object.insert(QStringLiteral("windowMode"), QStringLiteral("overlay"));
        object.insert(QStringLiteral("enableLiveSocket"), QJsonValue(false));
        QVERIFY(writeBytes(path, QJsonDocument(object).toJson(QJsonDocument::Indented)));

        SettingsStore store(path);
        const QStringList names{QStringLiteral("skip-findit"), QStringLiteral("also-skip")};
        store.setExcludeNames(names);
        store.setIndexHidden(true);
        store.setMaxResults(42);
        store.setWindowMode(QStringLiteral("window"));
        QCOMPARE(store.excludeNames(), names);
        QCOMPARE(store.indexHidden(), true);
        QCOMPARE(store.maxResults(), 42);
        QCOMPARE(store.windowMode(), QStringLiteral("window"));
        QVERIFY(store.save());

        SettingsStore loaded(path);
        QCOMPARE(loaded.excludeNames(), names);
        QCOMPARE(loaded.indexHidden(), true);
        QCOMPARE(loaded.maxResults(), 42);
        QCOMPARE(loaded.windowMode(), QStringLiteral("window"));

        store.setWindowMode(QStringLiteral("nope"));
        QCOMPARE(store.windowMode(), QStringLiteral("window"));
        SettingsStore persisted(path);
        QCOMPARE(persisted.windowMode(), QStringLiteral("window"));
    }

    void engineFindsAFile() {
        QTemporaryDir root(QStringLiteral("/tmp/findit-root-XXXXXX"));
        QTemporaryDir support(QStringLiteral("/tmp/findit-sup-XXXXXX"));
        QTemporaryDir config(QStringLiteral("/tmp/findit-cfg-XXXXXX"));
        QVERIFY(root.isValid());
        QVERIFY(support.isValid());
        QVERIFY(config.isValid());

        const QString markerName = QStringLiteral("alpha-findit-marker.txt");
        QVERIFY(writeBytes(root.filePath(markerName), QByteArrayLiteral("hello findit")));
        const QString settingsPath = config.filePath(QStringLiteral("settings.json"));
        QVERIFY(writeEngineSettings(settingsPath, root.path(), false));

        SettingsStore store(settingsPath);
        QCOMPARE(store.roots(), QStringList({root.path()}));
        QCOMPARE(store.indexContent(), true);
        QCOMPARE(store.indexHidden(), false);
        QCOMPARE(store.enableLiveSocket(), false);

        EngineBridge engine;
        QVERIFY2(engine.open(store, support.path(), true), qPrintable(engine.engineError()));
        QSignalSpy spy(&engine, &EngineBridge::searchCompleted);
        QVERIFY(spy.isValid());

        const QString query = QStringLiteral("alpha-findit-marker");
        engine.search(query);
        QTRY_COMPARE_WITH_TIMEOUT(spy.count() >= 1, true, 8000);

        QElapsedTimer timer;
        timer.start();
        while (!hitsContainFile(spy, markerName) && timer.elapsed() < 8000) {
            engine.search(query);
            QTest::qWait(200);
        }
        QVERIFY2(hitsContainFile(spy, markerName), "search hits did not include alpha-findit-marker.txt");
    }

    void liveSocketAppears() {
        QTemporaryDir root(QStringLiteral("/tmp/findit-live-XXXXXX"));
        QTemporaryDir support(QStringLiteral("/tmp/findit-lsup-XXXXXX"));
        QTemporaryDir config(QStringLiteral("/tmp/findit-lcfg-XXXXXX"));
        QVERIFY(root.isValid());
        QVERIFY(support.isValid());
        QVERIFY(config.isValid());

        const QString settingsPath = config.filePath(QStringLiteral("settings.json"));
        QVERIFY(writeEngineSettings(settingsPath, root.path(), true));
        SettingsStore store(settingsPath);
        QCOMPARE(store.roots(), QStringList({root.path()}));
        QCOMPARE(store.enableLiveSocket(), true);

        const QString socket = root.path() + QStringLiteral("/live-index.sock");
        QVERIFY2(socket.toUtf8().size() <= 103, qPrintable(socket));

        EngineBridge engine;
        QVERIFY2(engine.open(store, support.path(), true, socket), qPrintable(engine.engineError()));
        QTRY_VERIFY_WITH_TIMEOUT(QFileInfo::exists(socket), 5000);
    }

    void previewTextEditSave() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        const QString path = dir.filePath(QStringLiteral("note.txt"));
        QVERIFY(writeBytes(path, QByteArrayLiteral("hello")));

        PreviewProvider preview;
        preview.load(path, 0, 0, 0);
        QTRY_COMPARE(preview.kind(), QStringLiteral("text"));
        preview.beginEdit();
        preview.setEditedText(QStringLiteral("hello!"));
        QVERIFY(preview.dirty());
        preview.setEditedText(QStringLiteral("hello"));
        QVERIFY(!preview.dirty());
        preview.setEditedText(QStringLiteral("saved"));
        QVERIFY(preview.save());

        QFile saved(path);
        QVERIFY(saved.open(QIODevice::ReadOnly));
        QCOMPARE(QString::fromUtf8(saved.readAll()).trimmed(), QStringLiteral("saved"));
        QVERIFY(!preview.dirty());
    }

    void previewDirectoryAndImage() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        QVERIFY(QDir().mkpath(dir.filePath(QStringLiteral("nested"))));
        QVERIFY(writeBytes(dir.filePath(QStringLiteral("note.txt")), QByteArrayLiteral("note")));

        PreviewProvider preview;
        preview.load(dir.path(), 0, 0, 0);
        QTRY_COMPARE(preview.kind(), QStringLiteral("directory"));
        QVERIFY(preview.directoryCount() >= 2);

        // Encode a real 2x2 PNG with Qt rather than hand-writing IHDR/IDAT
        // bytes, so the decoder is actually exercised and libpng stays quiet.
        const QString pngPath = dir.filePath(QStringLiteral("pixel.png"));
        QImage image(2, 2, QImage::Format_RGB32);
        image.fill(Qt::blue);
        QVERIFY(image.save(pngPath, "PNG"));
        preview.load(pngPath, 0, 0, 0);
        QTRY_COMPARE(preview.kind(), QStringLiteral("image"));
        QCOMPARE(QSize(preview.imageWidth(), preview.imageHeight()), QSize(2, 2));
    }

    void trashAndUndo() {
        // QFile::moveToTrash needs the Trash on the file's filesystem. Point
        // XDG_DATA_HOME inside this temp directory, which keeps the file and
        // its Trash together and never touches $HOME or the real Trash.
        QTemporaryDir dir(QDir::tempPath() + QStringLiteral("/findit-trash-test-XXXXXX"));
        QVERIFY(dir.isValid());

        const QByteArray previousDataHome = qgetenv("XDG_DATA_HOME");
        const bool hadDataHome = qEnvironmentVariableIsSet("XDG_DATA_HOME");
        struct RestoreDataHome {
            QByteArray value;
            bool had;
            ~RestoreDataHome() {
                if (had)
                    qputenv("XDG_DATA_HOME", value);
                else
                    qunsetenv("XDG_DATA_HOME");
            }
        } restoreDataHome{previousDataHome, hadDataHome};

        const QString dataHome = dir.filePath(QStringLiteral("xdg-data"));
        QVERIFY(QDir().mkpath(dataHome));
        qputenv("XDG_DATA_HOME", dataHome.toUtf8());

        const QString path = dir.filePath(QStringLiteral("trash-me.txt"));
        QVERIFY(writeBytes(path, QByteArrayLiteral("bye")));

        FileActions actions;
        QVERIFY(actions.moveToTrash(path));
        QVERIFY(actions.canUndoTrash());
        QVERIFY(!QFileInfo::exists(path));
        QVERIFY(actions.undoTrash());
        QVERIFY(QFileInfo::exists(path));
    }

    void pickRootAndExcludePathLifecycle() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        const QString rootA = dir.filePath(QStringLiteral("root-a"));
        const QString rootB = dir.filePath(QStringLiteral("root-b"));
        const QString excluded = dir.filePath(QStringLiteral("skip-me"));
        const QString support = dir.filePath(QStringLiteral("support"));
        const QString settingsPath = dir.filePath(QStringLiteral("settings.json"));
        QVERIFY(QDir().mkpath(rootA));
        QVERIFY(QDir().mkpath(rootB));
        QVERIFY(QDir().mkpath(excluded));
        QVERIFY(QDir().mkpath(support));
        QVERIFY(writeEngineSettings(settingsPath, rootA, false));

        struct FakePicker : FilePicker {
            QString nextPath;
            QString nextError;
            void pickDirectory(
                const std::function<void(const QString &, const QString &)> &callback) override {
                callback(nextPath, nextError);
            }
        };

        Backend backend(settingsPath, support, false);
        auto picker = std::make_unique<FakePicker>();
        FakePicker *pickerPtr = picker.get();
        backend.actions()->setFilePicker(std::move(picker));

        QSignalSpy startedSpy(backend.actions(), &FileActions::pickStarted);
        QSignalSpy finishedSpy(backend.actions(), &FileActions::pickFinished);

        // Pick an additional search root.
        pickerPtr->nextPath = rootB;
        backend.pickRoot();
        QCOMPARE(startedSpy.count(), 1);
        QCOMPARE(finishedSpy.count(), 1);
        QVERIFY(backend.settings()->roots().contains(rootB));
        QVERIFY(!backend.settings()->excludePaths().contains(rootB));

        // Pick an excluded folder and verify removeExcludePath cleans it up.
        pickerPtr->nextPath = excluded;
        backend.pickExcludePath();
        QCOMPARE(startedSpy.count(), 2);
        QCOMPARE(finishedSpy.count(), 2);
        QVERIFY(backend.settings()->excludePaths().contains(excluded));
        QVERIFY(!backend.settings()->roots().contains(excluded));
        QVERIFY(backend.settings()->removeExcludePath(excluded));
        QVERIFY(!backend.settings()->excludePaths().contains(excluded));

        // Cancelled pick still emits pickStarted and pickFinished so the overlay restores.
        pickerPtr->nextPath.clear();
        pickerPtr->nextError.clear();
        backend.pickExcludePath();
        QCOMPARE(startedSpy.count(), 3);
        QCOMPARE(finishedSpy.count(), 3);
    }
};

int main(int argc, char **argv) {
    QGuiApplication app(argc, argv);
    BackendTests tc;
    return QTest::qExec(&tc, argc, argv);
}
#include "backend_tests.moc"
