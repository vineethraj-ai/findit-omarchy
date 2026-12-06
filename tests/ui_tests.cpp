#include <QDir>
#include <QFile>
#include <QGuiApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQmlError>
#include <QQuickItem>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QTemporaryDir>
#include <QtTest>
#include <QtTest/qtestkeyboard.h>
#include <QtTest/qtestmouse.h>

#include "backend.h"
#include "theme.h"
#include "translator.h"

// Qt 6.12 provides QTest::keyClicks for QWidget only. Same loop as that overload.
namespace QTest {
inline void keyClicks(QWindow *window, const QString &sequence,
                      Qt::KeyboardModifiers modifier = Qt::NoModifier, int delay = -1)
{
    for (const QChar &ch : sequence)
        keyClick(window, ch.toLatin1(), modifier, delay);
}
} // namespace QTest

namespace {

bool write(const QString &path, const QByteArray &contents) {
    QFile file(path);
    return file.open(QIODevice::WriteOnly) && file.write(contents) == contents.size();
}

// The window's item with this objectName. What a Repeater, ListView or Loader
// makes isn't a QObject child of the window, so findChild never finds it; walk
// the items instead. Popups aren't items: find those with findChild.
QQuickItem *item(QQuickItem *from, const QString &name) {
    for (auto *child : from->childItems()) {
        if (child->objectName() == name)
            return child;
        if (auto *found = item(child, name))
            return found;
    }
    return nullptr;
}

// Search reads the index once. The startup walk publishes the root before its
// children, and indexing stays set until that walk finishes.
bool indexReady(const Backend &backend) {
    return !backend.indexing() && backend.fileCount() >= 1;
}

} // namespace

class UiTests : public QObject {
    Q_OBJECT

private slots:
    void initTestCase() { QQuickStyle::setStyle("Material"); }

    void windowLoadsAndAnswersTheKeyboard() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        const QString files = dir.filePath(QStringLiteral("files"));
        QVERIFY(QDir().mkpath(files));
        QVERIFY(write(files + QStringLiteral("/Notes.txt"), "alpha beta gamma"));

        QJsonObject settings;
        settings.insert(QStringLiteral("schemaVersion"), 1);
        settings.insert(QStringLiteral("roots"), QJsonArray{files});
        settings.insert(QStringLiteral("excludeNames"), QJsonArray{QStringLiteral(".git")});
        settings.insert(QStringLiteral("excludePaths"), QJsonArray{});
        settings.insert(QStringLiteral("indexHidden"), false);
        settings.insert(QStringLiteral("indexContent"), true);
        settings.insert(QStringLiteral("contentMaxBytes"), 2097152);
        settings.insert(QStringLiteral("indexTags"), false);
        settings.insert(QStringLiteral("keepOfflineVolumes"), true);
        settings.insert(QStringLiteral("maxResults"), 20);
        settings.insert(QStringLiteral("windowMode"), QStringLiteral("window"));
        settings.insert(QStringLiteral("residentMode"), true);
        settings.insert(QStringLiteral("enableLiveSocket"), false);
        QVERIFY(write(dir.filePath(QStringLiteral("settings.json")),
                      QJsonDocument(settings).toJson(QJsonDocument::Compact)));

        // A temp language and theme, so the test never depends on the desktop's,
        // and a private index, so the engine does not walk the user's home.
        Translator translator(dir.filePath(QStringLiteral("language")));
        QCoreApplication::installTranslator(&translator);
        Theme theme(dir.path());
        Backend backend(dir.filePath(QStringLiteral("settings.json")), dir.filePath(QStringLiteral("support")),
                        true);
        if (!QTest::qWaitFor([&] { return indexReady(backend); }, 8000)) {
            const QString detail = QStringLiteral("index not ready files=%1 indexing=%2 error=%3 status=%4")
                                       .arg(backend.fileCount())
                                       .arg(backend.indexing())
                                       .arg(backend.engineError(), backend.statusMessage());
            QFAIL(qPrintable(detail));
        }

        QStringList warnings;
        QQmlApplicationEngine engine;
        connect(&engine, &QQmlEngine::warnings, this, [&](const QList<QQmlError> &errors) {
            for (const QQmlError &error : errors)
                warnings << error.toString();
        });
        engine.rootContext()->setContextProperty(QStringLiteral("translator"), &translator);
        engine.rootContext()->setContextProperty(QStringLiteral("theme"), &theme);
        engine.rootContext()->setContextProperty(QStringLiteral("backend"), &backend);
        engine.rootContext()->setContextProperty(QStringLiteral("launchVisible"), true);
        engine.load(QUrl(QStringLiteral("qrc:/Main.qml")));
        QVERIFY(!engine.rootObjects().isEmpty());
        auto *window = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());
        QVERIFY(window);
        QVERIFY(QTest::qWaitForWindowExposed(window));
        window->requestActivate();
        QVERIFY(QTest::qWaitForWindowActive(window));

        auto *searchField = item(window->contentItem(), QStringLiteral("searchField"));
        QVERIFY(searchField);
        QTRY_VERIFY(searchField->width() > 1 && searchField->height() > 1);
        const QPoint fieldPoint = searchField
                                      ->mapToScene(QPointF(searchField->width() / 2.0, searchField->height() / 2.0))
                                      .toPoint();
        QTest::mouseClick(window, Qt::LeftButton, Qt::NoModifier, fieldPoint);
        searchField->forceActiveFocus();
        QTest::keyClicks(window, QStringLiteral("Notes"));
        if (!searchField->property("text").toString().contains(QLatin1String("Notes"))) {
            QTest::mouseClick(window, Qt::LeftButton, Qt::NoModifier, fieldPoint);
            searchField->forceActiveFocus();
            QTest::keyClicks(window, QStringLiteral("Notes"));
        }

        auto *resultsList = item(window->contentItem(), QStringLiteral("resultsList"));
        QVERIFY(resultsList);
        // The keystroke search is one shot. If it ran before Notes.txt was
        // published, ask again with the same query once the walk has settled.
        if (backend.hitCount() < 1 && resultsList->property("count").toInt() < 1
            && backend.query().contains(QLatin1String("Notes"))) {
            QTRY_VERIFY_WITH_TIMEOUT(indexReady(backend), 8000);
            backend.setQuery(backend.query());
        }
        QTRY_VERIFY_WITH_TIMEOUT(backend.hitCount() >= 1 || resultsList->property("count").toInt() >= 1, 8000);
        QVERIFY(backend.query().contains(QLatin1String("Notes")));

        QTest::keyClick(window, Qt::Key_Down);
        if (backend.hitCount() >= 1 || resultsList->property("count").toInt() >= 1)
            QVERIFY(backend.selectedRow() >= 0);

        QTest::keyClick(window, Qt::Key_Comma, Qt::ControlModifier);
        auto *settingsDialog = window->findChild<QObject *>(QStringLiteral("settingsDialog"));
        QVERIFY(settingsDialog);
        QTRY_VERIFY(settingsDialog->property("opened").toBool());
        QTest::keyClick(window, Qt::Key_Escape);
        QTRY_VERIFY(!settingsDialog->property("opened").toBool());
        // A Material popup animates out: opened drops at once, visible after.
        QTRY_VERIFY(!settingsDialog->property("visible").toBool());

        QTest::keyClick(window, Qt::Key_I, Qt::ControlModifier);
        auto *whyRanked = window->findChild<QObject *>(QStringLiteral("whyRanked"));
        QVERIFY(whyRanked);
        QTRY_VERIFY(whyRanked->property("opened").toBool());
        QTest::keyClick(window, Qt::Key_Escape);
        QTRY_VERIFY(!whyRanked->property("opened").toBool());
        QTRY_VERIFY(!whyRanked->property("visible").toBool());

        QTest::keyClick(window, Qt::Key_F1);
        auto *shortcutHelp = window->findChild<QObject *>(QStringLiteral("shortcutHelp"));
        QVERIFY(shortcutHelp);
        QTRY_VERIFY(shortcutHelp->property("opened").toBool());
        QTest::keyClick(window, Qt::Key_Escape);
        QTRY_VERIFY(!shortcutHelp->property("opened").toBool());
        QTRY_VERIFY(!shortcutHelp->property("visible").toBool());

        // Escape clears a non-empty query. An empty query in resident mode
        // hides the window; either way the process must not be required to quit.
        if (backend.query().contains(QLatin1String("Notes"))) {
            QTest::keyClick(window, Qt::Key_Escape);
            QTRY_VERIFY(backend.query().isEmpty());
        }

        QVERIFY2(warnings.isEmpty(), qPrintable(warnings.join('\n')));
    }
};

int main(int argc, char *argv[]) {
    QGuiApplication app(argc, argv);
    UiTests tests;
    return QTest::qExec(&tests, argc, argv);
}

#include "ui_tests.moc"
