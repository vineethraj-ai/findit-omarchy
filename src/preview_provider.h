#pragma once

#include <QObject>
#include <QVariantList>
#include <QtQuick/QQuickTextDocument>
#include <memory>

class EngineBridge;
class QQmlEngine;

// Async preview of the selected path. kind is one of:
// empty, directory, pdf, image, markdown, code, text, media, binary, unavailable.
// Load work runs off the GUI thread. A newer load cancels an older one via a
// generation counter, and image://finditpreview URLs embed that generation.
//
// Editable kinds are text, code, and markdown when the file is local, writable,
// and at most 512 KiB. isDirty compares the editor text with the last saved
// text, so undoing back to the saved text clears it. save() uses QSaveFile
// with setDirectWriteFallback(false) and writes toRawText() with U+2029
// turned into '\n'.
//
// PDF pages are 0-based. Images and PDF pages are served by the provider
// installed with installImageProvider: image://finditpreview/img/<gen> and
// image://finditpreview/pdf/<gen>/<page>.
//
// prepareDocument installs the code highlighter (lines longer than 4000
// characters stay uncolored, but the multiline scan continues) or markdown
// with remote image loads refused.
class PreviewProvider : public QObject {
    Q_OBJECT
    Q_PROPERTY(QString kind READ kind NOTIFY changed)
    Q_PROPERTY(QString path READ path NOTIFY changed)
    Q_PROPERTY(quint32 fileId READ fileId NOTIFY changed)
    Q_PROPERTY(QString text READ text NOTIFY changed)
    Q_PROPERTY(QString editedText READ editedText WRITE setEditedText NOTIFY changed)
    Q_PROPERTY(bool dirty READ dirty NOTIFY changed)
    Q_PROPERTY(bool editable READ editable NOTIFY changed)
    Q_PROPERTY(bool editing READ editing NOTIFY changed)
    Q_PROPERTY(bool truncated READ truncated NOTIFY changed)
    Q_PROPERTY(QString error READ error NOTIFY changed)
    Q_PROPERTY(int pdfPageCount READ pdfPageCount NOTIFY changed)
    Q_PROPERTY(int pdfCurrentPage READ pdfCurrentPage NOTIFY changed)
    Q_PROPERTY(QString imageSource READ imageSource NOTIFY changed)
    Q_PROPERTY(int imageWidth READ imageWidth NOTIFY changed)
    Q_PROPERTY(int imageHeight READ imageHeight NOTIFY changed)
    Q_PROPERTY(QVariantList directoryEntries READ directoryEntries NOTIFY changed)
    Q_PROPERTY(int directoryCount READ directoryCount NOTIFY changed)
    Q_PROPERTY(bool directoryTruncated READ directoryTruncated NOTIFY changed)
    Q_PROPERTY(QString sizeText READ sizeText NOTIFY changed)
    Q_PROPERTY(QString mtimeText READ mtimeText NOTIFY changed)
    Q_PROPERTY(QString permissions READ permissions NOTIFY changed)
    Q_PROPERTY(QString symlinkTarget READ symlinkTarget NOTIFY changed)
    Q_PROPERTY(bool offline READ offline NOTIFY changed)
    Q_PROPERTY(QString mediaKind READ mediaKind NOTIFY changed)
    Q_PROPERTY(QVariantList snippets READ snippets NOTIFY changed)
    Q_PROPERTY(int snippetIndex READ snippetIndex NOTIFY changed)
    Q_PROPERTY(QString syntax READ syntax NOTIFY changed)

public:
    explicit PreviewProvider(QObject *parent = nullptr);
    ~PreviewProvider() override;

    void setEngine(EngineBridge *engine);
    void installImageProvider(QQmlEngine *engine);

    QString kind() const { return m_kind; }
    QString path() const { return m_path; }
    quint32 fileId() const { return m_fileId; }
    QString text() const { return m_text; }
    QString editedText() const { return m_editedText; }
    bool dirty() const;
    bool editable() const { return m_editable; }
    bool editing() const { return m_editing; }
    bool truncated() const { return m_truncated; }
    QString error() const { return m_error; }
    int pdfPageCount() const { return m_pdfPageCount; }
    int pdfCurrentPage() const { return m_pdfPage; }
    QString imageSource() const { return m_imageSource; }
    int imageWidth() const { return m_imageWidth; }
    int imageHeight() const { return m_imageHeight; }
    QVariantList directoryEntries() const { return m_directoryEntries; }
    int directoryCount() const { return m_directoryCount; }
    bool directoryTruncated() const { return m_directoryTruncated; }
    QString sizeText() const { return m_sizeText; }
    QString mtimeText() const { return m_mtimeText; }
    QString permissions() const { return m_permissions; }
    QString symlinkTarget() const { return m_symlinkTarget; }
    bool offline() const { return m_offline; }
    QString mediaKind() const { return m_mediaKind; }
    QVariantList snippets() const { return m_snippets; }
    int snippetIndex() const { return m_snippetIndex; }
    QString syntax() const { return m_syntax; }

    Q_INVOKABLE void load(const QString &path, quint32 fileId, quint32 hitFlags, quint32 fileFlags);
    Q_INVOKABLE void clear();
    Q_INVOKABLE void beginEdit();
    Q_INVOKABLE void cancelEdit();
    Q_INVOKABLE bool save();
    void setEditedText(const QString &text);
    Q_INVOKABLE void nextPdfPage();
    Q_INVOKABLE void prevPdfPage();
    Q_INVOKABLE void setPdfPage(int page);
    Q_INVOKABLE void nextSnippet();
    Q_INVOKABLE void prevSnippet();
    Q_INVOKABLE void prepareDocument(QQuickTextDocument *document);

signals:
    void changed();
    void saveFinished(bool ok, const QString &message);

private:
    EngineBridge *m_engine = nullptr;
    QString m_kind;
    QString m_path;
    quint32 m_fileId = 0;
    quint32 m_hitFlags = 0;
    quint32 m_fileFlags = 0;
    QString m_text;
    QString m_editedText;
    QString m_savedText;
    bool m_editable = false;
    bool m_editing = false;
    bool m_truncated = false;
    QString m_error;
    int m_pdfPageCount = 0;
    int m_pdfPage = 0;
    QString m_imageSource;
    int m_imageWidth = 0;
    int m_imageHeight = 0;
    QVariantList m_directoryEntries;
    int m_directoryCount = 0;
    bool m_directoryTruncated = false;
    QString m_sizeText;
    QString m_mtimeText;
    QString m_permissions;
    QString m_symlinkTarget;
    bool m_offline = false;
    QString m_mediaKind;
    QVariantList m_snippets;
    int m_snippetIndex = -1;
    QString m_syntax;
    quint64 m_generation = 0;

    // Image/PDF caches, highlighter, and the worker. Defined in preview_provider.cpp.
    struct Private;
    std::unique_ptr<Private> m_private;
};
