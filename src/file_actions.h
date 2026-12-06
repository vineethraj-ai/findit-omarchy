#pragma once

#include <QObject>
#include <functional>
#include <memory>

class EngineBridge;

// Directory picker. The callback runs on the GUI thread. An empty path with
// an empty error means the user cancelled. Tests install a fake.
class FilePicker {
public:
    virtual ~FilePicker() = default;
    virtual void pickDirectory(const std::function<void(const QString &path, const QString &error)> &callback) = 0;
};

// xdg-open, omarchy-launch-editor, FileManager1.ShowItems, clipboard,
// Trash + undo (at most 20), and the portal folder picker.
class FileActions : public QObject {
    Q_OBJECT
    Q_PROPERTY(bool canUndoTrash READ canUndoTrash NOTIFY canUndoTrashChanged)
    Q_PROPERTY(QString toast READ toast NOTIFY toastChanged)

public:
    explicit FileActions(QObject *parent = nullptr);

    void setEngine(EngineBridge *engine);
    void setFilePicker(std::unique_ptr<FilePicker> picker);

    bool canUndoTrash() const { return !m_undo.isEmpty(); }
    QString toast() const { return m_toast; }

    Q_INVOKABLE void openFile(const QString &path);
    Q_INVOKABLE void openInEditor(const QString &path);
    Q_INVOKABLE void revealInFileManager(const QString &path);
    Q_INVOKABLE void copyPath(const QString &path);
    Q_INVOKABLE void copyText(const QString &text);
    Q_INVOKABLE bool moveToTrash(const QString &path);
    Q_INVOKABLE bool undoTrash();
    Q_INVOKABLE void pickDirectory();

signals:
    void canUndoTrashChanged();
    void toastChanged();
    void toastMessage(const QString &message);
    void pickStarted();
    void pickFinished();
    void directoryPicked(const QString &path);
    void pickFailed(const QString &error);

private:
    void setToast(const QString &message);

    EngineBridge *m_engine = nullptr;
    std::unique_ptr<FilePicker> m_picker;
    struct TrashItem {
        QString originalPath;
        QString trashPath;
    };
    QList<TrashItem> m_undo;
    QString m_toast;
};
