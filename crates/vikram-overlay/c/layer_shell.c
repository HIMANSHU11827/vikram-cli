#include <gtk/gtk.h>
#include <gdk/gdkwayland.h>
#include <wayland-client.h>
#include <stdlib.h>
#include <string.h>
#include "wlr-layer-shell-unstable-v1-client-protocol.h"

typedef struct {
    GtkWindow *window;
    struct wl_display *wl_display;
    struct wl_surface *wl_surface;
    struct zwlr_layer_shell_v1 *layer_shell;
    struct zwlr_layer_surface_v1 *layer_surface;
    int configured;
    int close_window;
} VikramLayerShell;

static void registry_global(
    void *data,
    struct wl_registry *registry,
    uint32_t name,
    const char *interface,
    uint32_t version
) {
    struct zwlr_layer_shell_v1 **out = (struct zwlr_layer_shell_v1 **)data;
    if (strcmp(interface, zwlr_layer_shell_v1_interface.name) == 0) {
        uint32_t v = version < 4 ? version : 4;
        *out = wl_registry_bind(registry, name, &zwlr_layer_shell_v1_interface, v);
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static struct zwlr_layer_shell_v1 *bind_layer_shell(struct wl_display *wl_disp) {
    if (!wl_disp) return NULL;
    struct zwlr_layer_shell_v1 *shell = NULL;
    struct wl_registry *reg = wl_display_get_registry(wl_disp);
    if (!reg) return NULL;
    wl_registry_add_listener(reg, &registry_listener, &shell);
    wl_display_roundtrip(wl_disp);
    wl_registry_destroy(reg);
    return shell;
}

static void layer_surface_configure(
    void *data,
    struct zwlr_layer_surface_v1 *surface,
    uint32_t serial,
    uint32_t width,
    uint32_t height
) {
    VikramLayerShell *ctx = (VikramLayerShell *)data;
    zwlr_layer_surface_v1_ack_configure(surface, serial);
    ctx->configured = 1;
    if (width > 0 && height > 0 && ctx->window) {
        gtk_window_resize(ctx->window, (gint)width, (gint)height);
    }
    if (ctx->wl_surface) {
        wl_surface_commit(ctx->wl_surface);
    }
}

static void layer_surface_closed(void *data, struct zwlr_layer_surface_v1 *surface) {
    VikramLayerShell *ctx = (VikramLayerShell *)data;
    (void)surface;
    if (ctx && ctx->close_window && ctx->window) {
        gtk_window_close(ctx->window);
        return;
    }
    gtk_main_quit();
}

static const struct zwlr_layer_surface_v1_listener layer_surface_listener = {
    .configure = layer_surface_configure,
    .closed = layer_surface_closed,
};

int vikram_layer_shell_supported(void) {
    GdkDisplay *disp = gdk_display_get_default();
    if (!disp || !GDK_IS_WAYLAND_DISPLAY(disp)) {
        return 0;
    }
    struct wl_display *wl_disp = gdk_wayland_display_get_wl_display(disp);
    struct zwlr_layer_shell_v1 *shell = bind_layer_shell(wl_disp);
    if (!shell) return 0;
    zwlr_layer_shell_v1_destroy(shell);
    return 1;
}

static void *attach_layer_window(
    GtkWindow *window,
    const char *namespace,
    int floating,
    int width,
    int height,
    int x,
    int y
) {
    if (!window) return NULL;
    GdkDisplay *disp = gdk_display_get_default();
    if (!disp || !GDK_IS_WAYLAND_DISPLAY(disp)) return NULL;

    struct wl_display *wl_disp = gdk_wayland_display_get_wl_display(disp);
    struct zwlr_layer_shell_v1 *shell = bind_layer_shell(wl_disp);
    if (!shell) return NULL;

    gtk_widget_realize(GTK_WIDGET(window));
    GdkWindow *gdk_win = gtk_widget_get_window(GTK_WIDGET(window));
    if (!gdk_win || !GDK_IS_WAYLAND_WINDOW(gdk_win)) {
        zwlr_layer_shell_v1_destroy(shell);
        return NULL;
    }

    gdk_wayland_window_set_use_custom_surface(gdk_win);
    struct wl_surface *wl_surf = gdk_wayland_window_get_wl_surface(gdk_win);
    if (!wl_surf) {
        zwlr_layer_shell_v1_destroy(shell);
        return NULL;
    }

    struct zwlr_layer_surface_v1 *ls = zwlr_layer_shell_v1_get_layer_surface(
        shell,
        wl_surf,
        NULL,
        ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY,
        namespace
    );
    if (!ls) {
        zwlr_layer_shell_v1_destroy(shell);
        return NULL;
    }

    VikramLayerShell *ctx = (VikramLayerShell *)calloc(1, sizeof(VikramLayerShell));
    ctx->window = window;
    ctx->wl_display = wl_disp;
    ctx->wl_surface = wl_surf;
    ctx->layer_shell = shell;
    ctx->layer_surface = ls;
    ctx->close_window = floating;

    if (floating) {
        zwlr_layer_surface_v1_set_anchor(
            ls,
            ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP |
            ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT
        );
        zwlr_layer_surface_v1_set_margin(ls, y < 0 ? 0 : y, 0, 0, x < 0 ? 0 : x);
        zwlr_layer_surface_v1_set_size(ls, width > 0 ? (uint32_t)width : 0, height > 0 ? (uint32_t)height : 0);
        zwlr_layer_surface_v1_set_exclusive_zone(ls, -1);
        zwlr_layer_surface_v1_set_keyboard_interactivity(
            ls,
            ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_ON_DEMAND
        );
    } else {
        zwlr_layer_surface_v1_set_anchor(
            ls,
            ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP |
            ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM |
            ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT |
            ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT
        );
        zwlr_layer_surface_v1_set_exclusive_zone(ls, -1);
        zwlr_layer_surface_v1_set_keyboard_interactivity(
            ls,
            ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE
        );
        zwlr_layer_surface_v1_set_size(ls, 0, 0);
    }
    zwlr_layer_surface_v1_add_listener(ls, &layer_surface_listener, ctx);

    wl_surface_commit(wl_surf);
    wl_display_roundtrip(wl_disp);
    return ctx;
}

void vikram_layer_shell_detach(void *ptr) {
    VikramLayerShell *ctx = (VikramLayerShell *)ptr;
    if (!ctx) return;
    if (ctx->layer_surface) {
        zwlr_layer_surface_v1_destroy(ctx->layer_surface);
        ctx->layer_surface = NULL;
    }
    if (ctx->layer_shell) {
        zwlr_layer_shell_v1_destroy(ctx->layer_shell);
        ctx->layer_shell = NULL;
    }
    if (ctx->wl_display) {
        wl_display_flush(ctx->wl_display);
    }
    ctx->window = NULL;
    free(ctx);
}

void *vikram_layer_shell_attach(GtkWindow *window) {
    return attach_layer_window(window, "vikram-overlay", 0, 0, 0, 0, 0);
}

void *vikram_layer_shell_attach_panel(
    GtkWindow *window,
    const char *namespace,
    int width,
    int height,
    int x,
    int y
) {
    return attach_layer_window(window, namespace, 1, width, height, x, y);
}

void vikram_layer_shell_set_keyboard(void *ptr, int enabled) {
    VikramLayerShell *ctx = (VikramLayerShell *)ptr;
    if (!ctx || !ctx->layer_surface || !ctx->wl_surface) return;
    zwlr_layer_surface_v1_set_keyboard_interactivity(
        ctx->layer_surface,
        enabled
            ? ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_ON_DEMAND
            : ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE
    );
    wl_surface_commit(ctx->wl_surface);
}
