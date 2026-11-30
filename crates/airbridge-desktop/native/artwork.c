#include <dlfcn.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

/* Load the stable GdkPixbuf/GObject C ABI only in the artwork child process.
 * This keeps desktop startup and the audio service independent of the library.
 */
typedef struct _GdkPixbuf Pixbuf;
typedef struct _GdkPixbufLoader Loader;
typedef struct _GError Error;
typedef void (*Callback)(void);
typedef struct _GClosure Closure;
typedef void (*ClosureNotify)(void *, Closure *);

struct sizing {
    int edge;
    int allowed;
    void (*set_size)(Loader *, int, int);
};

static void prepare_size(Loader *loader, int width, int height, struct sizing *sizing) {
    if (sizing->allowed < 0 || width < 1 || width > 8192 || height < 1 ||
        height > 8192 || width * height > 16000000) {
        sizing->allowed = -1;
        sizing->set_size(loader, 1, 1);
        return;
    }
    sizing->allowed = 1;

    const int longer = width > height ? width : height;
    if (longer <= sizing->edge)
        return;

    width = width * sizing->edge / longer;
    height = height * sizing->edge / longer;
    sizing->set_size(loader, width > 0 ? width : 1, height > 0 ? height : 1);
}

size_t vow_thumbnail(const uint8_t *data, size_t size, uint8_t *output, size_t capacity,
                     int edge) {
    const char *kind;
    if (size >= 8 && memcmp(data, "\x89PNG\r\n\x1a\n", 8) == 0)
        kind = "png";
    else if (size >= 3 && memcmp(data, "\xff\xd8\xff", 3) == 0)
        kind = "jpeg";
    else if (size >= 12 && memcmp(data, "RIFF", 4) == 0 && memcmp(data + 8, "WEBP", 4) == 0)
        kind = "webp";
    else
        return 0;

    void *lib = dlopen("libgdk_pixbuf-2.0.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!lib)
        return 0;

    size_t result = 0;
    Loader *loader = NULL;
    Pixbuf *oriented = NULL;
    Pixbuf *composited = NULL;
    Loader *(*gdk_pixbuf_loader_new_with_type)(const char *, Error **);
    void (*gdk_pixbuf_loader_set_size)(Loader *, int, int);
    int (*gdk_pixbuf_loader_write)(Loader *, const uint8_t *, size_t, Error **);
    int (*gdk_pixbuf_loader_close)(Loader *, Error **);
    Pixbuf *(*gdk_pixbuf_loader_get_pixbuf)(Loader *);
    unsigned long (*g_signal_connect_data)(void *, const char *, Callback, void *, ClosureNotify, int);
    Pixbuf *(*gdk_pixbuf_apply_embedded_orientation)(Pixbuf *);
    int (*gdk_pixbuf_get_width)(const Pixbuf *);
    int (*gdk_pixbuf_get_height)(const Pixbuf *);
    int (*gdk_pixbuf_get_has_alpha)(const Pixbuf *);
    Pixbuf *(*gdk_pixbuf_composite_color_simple)(const Pixbuf *, int, int, int, int, int, uint32_t, uint32_t);
    int (*gdk_pixbuf_save_to_bufferv)(Pixbuf *, char **, size_t *, const char *, char **, char **, Error **);
    void (*g_object_unref)(void *);
    void (*g_free)(void *);

#define LOAD(name) do { if (!(name = dlsym(lib, #name))) goto done; } while (0)
    LOAD(gdk_pixbuf_loader_new_with_type);
    LOAD(gdk_pixbuf_loader_set_size);
    LOAD(gdk_pixbuf_loader_write);
    LOAD(gdk_pixbuf_loader_close);
    LOAD(gdk_pixbuf_loader_get_pixbuf);
    LOAD(g_signal_connect_data);
    LOAD(gdk_pixbuf_apply_embedded_orientation);
    LOAD(gdk_pixbuf_get_width);
    LOAD(gdk_pixbuf_get_height);
    LOAD(gdk_pixbuf_get_has_alpha);
    LOAD(gdk_pixbuf_composite_color_simple);
    LOAD(gdk_pixbuf_save_to_bufferv);
    LOAD(g_object_unref);
    LOAD(g_free);
#undef LOAD

    loader = gdk_pixbuf_loader_new_with_type(kind, NULL);
    if (!loader)
        goto done;
    struct sizing sizing = { edge, 0, gdk_pixbuf_loader_set_size };
    g_signal_connect_data(loader, "size-prepared", (Callback)prepare_size, &sizing, NULL, 0);
    const int written = gdk_pixbuf_loader_write(loader, data, size, NULL);
    const int closed = gdk_pixbuf_loader_close(loader, NULL);
    if (!written || !closed || sizing.allowed != 1)
        goto done;

    Pixbuf *image = gdk_pixbuf_loader_get_pixbuf(loader);
    if (!image)
        goto done;
    oriented = gdk_pixbuf_apply_embedded_orientation(image);
    if (!oriented)
        goto done;
    image = oriented;
    const int width = gdk_pixbuf_get_width(image);
    const int height = gdk_pixbuf_get_height(image);
    if (width < 1 || width > edge || height < 1 || height > edge)
        goto done;

    if (gdk_pixbuf_get_has_alpha(image)) {
        /* Flatten transparency onto a neutral background, using nearest-neighbor sampling. */
        composited = gdk_pixbuf_composite_color_simple(image, width, height, 0, 255, 1, 0x202020, 0x202020);
        if (!composited)
            goto done;
        image = composited;
    }

    char *option_keys[] = { "quality", NULL };
    char *qualities[] = { "82", "65", "45", "30" };
    for (size_t i = 0; i < sizeof qualities / sizeof qualities[0]; i++) {
        char *option_values[] = { qualities[i], NULL };
        char *bytes = NULL;
        size_t length = 0;
        int saved = gdk_pixbuf_save_to_bufferv(image, &bytes, &length, "jpeg",
                                              option_keys, option_values, NULL);
        if (saved && bytes && length <= capacity) {
            memcpy(output, bytes, length);
            result = length;
        }
        g_free(bytes);
        if (result)
            break;
    }

done:
    if (composited)
        g_object_unref(composited);
    if (oriented)
        g_object_unref(oriented);
    if (loader)
        g_object_unref(loader);
    /* GTypes registered by this library outlive loaders and pixbufs. The
     * dedicated child exits immediately, so leave the library mapped until exit.
     */
    return result;
}
