#pragma once

#include "engine_bridge.h"
#include "file_actions.h"
#include "preview_provider.h"
#include "result_model.h"
#include "settings_store.h"

#include <QObject>

// Facade QML uses as `backend`. The app also sets context properties
// `theme`, `translator`, and `launchVisible` (bool). Main.qml binds
// `visible: launchVisible`.
//
// QML objectNames the tests look up:
//   searchField, resultsList, emptyState, statusText, toast, scopeChip
//   settingsButton, helpButton, previewPane, previewEditor, previewBody
//   settingsDialog, whyRanked, shortcutHelp
//   discardDialog, discardSave, discardDiscard, discardCancel
//
// Escape order: an open dialog or popup consumes it, then a dirty preview
// asks Save / Discard / Cancel (dismiss means Cancel), then a non-empty
// query is cleared, then a resident window hides, otherwise the process quits.
// Ctrl+Q always asks when dirty and then quits.
class Backend : public QObject {
    Q_OBJECT
    Q_PROPERTY(ResultModel *results READ results CONSTANT)
    Q_PROPERTY(PreviewProvider *preview READ preview CONSTANT)
    Q_PROPERTY(SettingsStore *settings READ settings CONSTANT)
    Q_PROPERTY(QString query READ query WRITE setQuery NOTIFY queryChanged)
    Q_PROPERTY(QString activeScope READ activeScope NOTIFY stateChanged)
    Q_PROPERTY(int filterErrorOffset READ filterErrorOffset NOTIFY stateChanged)
    Q_PROPERTY(int hitCount READ hitCount NOTIFY stateChanged)
    Q_PROPERTY(double elapsedMs READ elapsedMs NOTIFY stateChanged)
    Q_PROPERTY(int selectedRow READ selectedRow WRITE selectRow NOTIFY stateChanged)
    Q_PROPERTY(bool indexing READ indexing NOTIFY stateChanged)
    Q_PROPERTY(bool watcherDegraded READ watcherDegraded NOTIFY stateChanged)
    Q_PROPERTY(quint32 fileCount READ fileCount NOTIFY stateChanged)
    Q_PROPERTY(quint64 walkFilesSeen READ walkFilesSeen NOTIFY stateChanged)
    Q_PROPERTY(QString statusMessage READ statusMessage NOTIFY stateChanged)
    Q_PROPERTY(QString engineError READ engineError NOTIFY stateChanged)
    Q_PROPERTY(QString liveSocketPath READ liveSocketPath NOTIFY stateChanged)
    Q_PROPERTY(bool residentMode READ residentMode NOTIFY stateChanged)
    Q_PROPERTY(QString windowMode READ windowMode NOTIFY stateChanged)
    Q_PROPERTY(bool previewDirty READ previewDirty NOTIFY stateChanged)
    Q_PROPERTY(QString toast READ toast NOTIFY stateChanged)
    Q_PROPERTY(QString pendingAction READ pendingAction NOTIFY stateChanged)

public:
    explicit Backend(QObject *parent = nullptr);
    // Tests pass a settings file and an index directory of their own.
    Backend(const QString &settingsPath, const QString &appSupportDir, bool persist, QObject *parent = nullptr);
    ~Backend() override;

    ResultModel *results() const { return m_results; }
    PreviewProvider *preview() const { return m_preview; }
    SettingsStore *settings() const { return m_settings; }
    EngineBridge *engine() const { return m_engine; }
    FileActions *actions() const { return m_actions; }

    QString query() const { return m_query; }
    QString activeScope() const;
    int filterErrorOffset() const { return m_filterErrorOffset; }
    int hitCount() const { return m_hitCount; }
    double elapsedMs() const { return m_elapsedMs; }
    int selectedRow() const { return m_selectedRow; }
    bool indexing() const;
    bool watcherDegraded() const;
    quint32 fileCount() const;
    quint64 walkFilesSeen() const;
    QString statusMessage() const;
    QString engineError() const;
    QString liveSocketPath() const;
    bool residentMode() const;
    QString windowMode() const;
    bool previewDirty() const;
    QString toast() const;
    // "hide", "quit", "clear", or "navigate" while a discard question is up.
    QString pendingAction() const { return m_pendingAction; }

    Q_INVOKABLE void setQuery(const QString &text);
    Q_INVOKABLE void moveSelection(int delta);
    Q_INVOKABLE void pageSelection(int pages);
    Q_INVOKABLE void selectRow(int row);
    Q_INVOKABLE void openSelected();
    Q_INVOKABLE void openSelectedInEditor();
    Q_INVOKABLE void revealSelected();
    Q_INVOKABLE void copySelectedPath();
    Q_INVOKABLE void trashSelected();
    Q_INVOKABLE void undoTrash();
    Q_INVOKABLE void togglePreviewEdit();
    Q_INVOKABLE bool savePreview();
    Q_INVOKABLE void clearQuery();
    Q_INVOKABLE void clearScope();
    Q_INVOKABLE void reindex();
    Q_INVOKABLE void compact();
    Q_INVOKABLE void applySettings();
    Q_INVOKABLE void pickRoot();
    Q_INVOKABLE void pickExcludePath();
    Q_INVOKABLE QVariantMap whyRanked(int row);
    Q_INVOKABLE QVariantList historyForRow(int row);
    Q_INVOKABLE void nextPdfPage();
    Q_INVOKABLE void prevPdfPage();
    Q_INVOKABLE void nextSnippet();
    Q_INVOKABLE void prevSnippet();
    // Save, discard, or cancel the question raised by requestClose.
    Q_INVOKABLE void resolveDiscard(const QString &choice);
    Q_INVOKABLE void requestClose(const QString &action);

    void showQuery(const QString &text);
    void focusSearch();

signals:
    void queryChanged();
    void stateChanged();
    void toastChanged();
    void requestHide();
    void requestQuit();
    void requestFocusSearch();
    void openSettings();
    void openWhyRanked();
    void openHelp();
    void askDiscard();

private:
    void wire();
    void loadPreviewForRow(int row);
    SearchHit selectedHit() const;
    void setToast(const QString &message);
    void finishPending();

    SettingsStore *m_settings = nullptr;
    EngineBridge *m_engine = nullptr;
    ResultModel *m_results = nullptr;
    PreviewProvider *m_preview = nullptr;
    FileActions *m_actions = nullptr;
    QString m_query;
    int m_filterErrorOffset = 0;
    int m_hitCount = 0;
    double m_elapsedMs = 0;
    int m_selectedRow = -1;
    QString m_toast;
    QString m_pendingAction;
    enum class PickTarget { Root, ExcludePath };
    PickTarget m_pickTarget = PickTarget::Root;
    quint64 m_seenQueryId = 0;
    quint32 m_lastFileCount = 0;
    bool m_wasIndexing = false;
};
