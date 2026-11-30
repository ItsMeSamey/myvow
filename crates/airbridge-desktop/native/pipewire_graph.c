/* Observe program routing on the same PipeWire server as the Pulse client. */
#include <dlfcn.h>
#include <errno.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <pipewire/pipewire.h>

/* The registry and loop methods come from the SDK's versioned SPA interfaces.
 * Load only the exported lifecycle functions. PulseAudio-only systems may
 * start VOW without having libpipewire installed. */
struct graph_api {
    __typeof__(pw_init) *init;
    __typeof__(pw_loop_new) *loop_new;
    __typeof__(pw_context_new) *context_new;
    __typeof__(pw_context_connect) *connect;
    __typeof__(pw_proxy_destroy) *proxy_destroy;
    __typeof__(pw_proxy_add_listener) *proxy_add_listener;
    __typeof__(pw_proxy_get_id) *proxy_get_id;
    __typeof__(pw_core_disconnect) *disconnect;
    __typeof__(pw_context_destroy) *context_destroy;
    __typeof__(pw_loop_destroy) *loop_destroy;
};

static struct graph_api api;
static bool available;
static pthread_once_t initialized = PTHREAD_ONCE_INIT;

static void load_api(void)
{
    void *library = dlopen("libpipewire-0.3.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!library)
        return;

#define LOAD(field, symbol) api.field = dlsym(library, #symbol)
    LOAD(init, pw_init);
    LOAD(loop_new, pw_loop_new);
    LOAD(context_new, pw_context_new);
    LOAD(connect, pw_context_connect);
    LOAD(proxy_destroy, pw_proxy_destroy);
    LOAD(proxy_add_listener, pw_proxy_add_listener);
    LOAD(proxy_get_id, pw_proxy_get_id);
    LOAD(disconnect, pw_core_disconnect);
    LOAD(context_destroy, pw_context_destroy);
    LOAD(loop_destroy, pw_loop_destroy);
#undef LOAD

    if (!api.init || !api.loop_new || !api.context_new || !api.connect ||
        !api.proxy_destroy || !api.proxy_add_listener || !api.proxy_get_id || !api.disconnect || !api.context_destroy ||
        !api.loop_destroy) {
        dlclose(library);
        return;
    }
    /* The process shares one initialized provider library across sessions. */
    api.init(NULL, NULL);
    available = true;
}

enum graph_kind { GRAPH_NODE, GRAPH_PORT, GRAPH_LINK, GRAPH_REMOVE, GRAPH_PORT_COUNT };
typedef void (*graph_event)(void *data, uint32_t kind, uint32_t id, uint64_t serial,
                            uint32_t node, uint32_t port, uint32_t peer, uint32_t peer_port,
                            const char *class_or_direction, const char *channel, uint32_t control);

/* Bind the reported port count to this registry object generation. */
struct program_node {
    struct spa_list link;
    struct graph_watch *watch;
    struct pw_proxy *proxy;
    struct spa_hook proxy_hook;
    struct spa_hook node_hook;
    uint32_t id;
    uint64_t serial;
    uint32_t count;
    bool retired;
    bool node_listening;
};

struct graph_watch {
    struct pw_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct spa_hook core_hook;
    struct spa_hook registry_hook;
    struct spa_list programs;
    bool bindings_pending;
    bool core_listening;
    bool registry_listening;
    graph_event event;
    void *data;
    uint32_t cookie;
    int sequence;
    bool same_server;
    bool synchronized;
    bool failed;
};

static void core_info(void *data, const struct pw_core_info *info)
{
    struct graph_watch *watch = data;
    watch->same_server = watch->cookie == info->cookie;
    if (!watch->same_server)
        watch->failed = true;
}

static void core_done(void *data, uint32_t id, int sequence)
{
    struct graph_watch *watch = data;
    if (id == PW_ID_CORE && sequence == watch->sequence)
        watch->synchronized = true;
}

static void emit_count(struct program_node *program, uint32_t count)
{
    const uint32_t none = UINT32_MAX;
    if (program->count == count)
        return;
    program->count = count;
    if (!program->watch->failed)
        program->watch->event(program->watch->data, GRAPH_PORT_COUNT,
                              program->id, program->serial, count,
                              none, none, none, NULL, NULL, none);
}

static void program_unavailable(void *data)
{
    struct program_node *program = data;
    program->retired = true;
    emit_count(program, UINT32_MAX);
}

static const struct pw_proxy_events program_proxy_events = {
    .version = PW_VERSION_PROXY_EVENTS,
    .removed = program_unavailable,
};

static void program_info(void *data, const struct pw_node_info *info)
{
    struct program_node *program = data;
    if (program->retired || program->watch->failed)
        return;
    if (info->id != program->id) {
        program_unavailable(program);
        return;
    }
    if (info->change_mask & PW_NODE_CHANGE_MASK_OUTPUT_PORTS)
        emit_count(program, info->n_output_ports);
}

static const struct pw_node_events program_events = {
    .version = PW_VERSION_NODE_EVENTS,
    .info = program_info,
};

static void core_error(void *data, uint32_t id, int sequence, int error, const char *message)
{
    (void)sequence;
    (void)message;
    struct graph_watch *watch = data;
    struct program_node *program;
    spa_list_for_each(program, &watch->programs, link) {
        if (id == api.proxy_get_id(program->proxy)) {
            program_unavailable(program);
            return;
        }
    }
    /* A short-lived program may already have been removed locally when the
     * server replies that its earlier bind could not find that global. */
    if (id != PW_ID_CORE && watch->registry &&
        id != api.proxy_get_id((struct pw_proxy *)watch->registry) &&
        (error == -ESTALE || error == -ENOENT || error == -ENOSYS))
        return;
    watch->failed = true;
}

static const struct pw_core_events core_events = {
    .version = PW_VERSION_CORE_EVENTS,
    .info = core_info,
    .done = core_done,
    .error = core_error,
};

static uint64_t number(const struct spa_dict *props, const char *key)
{
    const char *text = spa_dict_lookup(props, key);
    if (!text || *text < '0' || *text > '9')
        return UINT64_MAX;
    char *end;
    errno = 0;
    uintmax_t value = strtoumax(text, &end, 10);
    if (errno || *end || value >= UINT64_MAX)
        return UINT64_MAX;
    return (uint64_t)value;
}

static uint32_t object_id(const struct spa_dict *props, const char *key)
{
    uint64_t value = number(props, key);
    return value < UINT32_MAX ? (uint32_t)value : UINT32_MAX;
}

static uint32_t control_flag(const struct spa_dict *props)
{
    const char *value = spa_dict_lookup(props, "port.control");
    if (!value || strcmp(value, "false") == 0 || strcmp(value, "0") == 0)
        return 0;
    if (strcmp(value, "true") == 0 || strcmp(value, "1") == 0)
        return 1;
    return UINT32_MAX;
}

static void bind_program(struct graph_watch *watch, uint32_t id, uint64_t serial, uint32_t version)
{
    if (serial == UINT64_MAX || version < PW_VERSION_NODE)
        return;
    struct program_node *program = calloc(1, sizeof(*program));
    if (!program)
        return;
    struct pw_node *node = pw_registry_bind(watch->registry, id, PW_TYPE_INTERFACE_Node,
                                            PW_VERSION_NODE, 0);
    if (!node) {
        free(program);
        return;
    }
    program->watch = watch;
    program->id = id;
    program->serial = serial;
    program->count = UINT32_MAX;
    program->proxy = (struct pw_proxy *)node;
    spa_list_append(&watch->programs, &program->link);
    api.proxy_add_listener(program->proxy, &program->proxy_hook, &program_proxy_events, program);
    if (pw_node_add_listener(node, &program->node_hook, &program_events, program) < 0) {
        program_unavailable(program);
        return;
    }
    program->node_listening = true;
    watch->bindings_pending = true;
}

static void release_program(struct program_node *program)
{
    program->retired = true;
    spa_list_remove(&program->link);
    /* PipeWire can retain a destroyed proxy until its server acknowledges
     * the operation. Our callback storage belongs to this program. */
    if (program->node_listening)
        spa_hook_remove(&program->node_hook);
    spa_hook_remove(&program->proxy_hook);
    api.proxy_destroy(program->proxy);
    free(program);
}

static void global_added(void *data, uint32_t id, uint32_t permissions, const char *type,
                         uint32_t version, const struct spa_dict *props)
{
    struct graph_watch *watch = data;
    if (watch->failed || !props)
        return;
    const uint32_t none = UINT32_MAX;
    uint64_t serial = number(props, "object.serial");
    if (strcmp(type, PW_TYPE_INTERFACE_Node) == 0) {
        const char *media_class = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
        watch->event(watch->data, GRAPH_NODE, id, serial, none, none, none, none,
                     media_class, NULL, none);
        if ((permissions & PW_PERM_R) && media_class && strcmp(media_class, "Stream/Output/Audio") == 0)
            bind_program(watch, id, serial, version);
    } else if (strcmp(type, PW_TYPE_INTERFACE_Port) == 0) {
        /* A channel label alone cannot establish that an interleaved port
         * contains only that channel. Certify the per-channel DSP audio format. */
        const char *format = spa_dict_lookup(props, "format.dsp");
        const char *channel = format && strcmp(format, "32 bit float mono audio") == 0
            ? spa_dict_lookup(props, "audio.channel") : NULL;
        watch->event(watch->data, GRAPH_PORT, id, serial, object_id(props, PW_KEY_NODE_ID),
                     none, none, none, spa_dict_lookup(props, PW_KEY_PORT_DIRECTION),
                     channel, control_flag(props));
    } else if (strcmp(type, PW_TYPE_INTERFACE_Link) == 0) {
        watch->event(watch->data, GRAPH_LINK, id, serial,
                     object_id(props, PW_KEY_LINK_OUTPUT_NODE), object_id(props, PW_KEY_LINK_OUTPUT_PORT),
                     object_id(props, PW_KEY_LINK_INPUT_NODE), object_id(props, PW_KEY_LINK_INPUT_PORT),
                     NULL, NULL, none);
    }
}

static void global_removed(void *data, uint32_t id)
{
    struct graph_watch *watch = data;
    const uint32_t none = UINT32_MAX;
    struct program_node *program;
    spa_list_for_each(program, &watch->programs, link) {
        if (program->id == id) {
            release_program(program);
            break;
        }
    }
    if (!watch->failed)
        watch->event(watch->data, GRAPH_REMOVE, id, UINT64_MAX, none, none, none, none,
                     NULL, NULL, none);
}

static const struct pw_registry_events registry_events = {
    .version = PW_VERSION_REGISTRY_EVENTS,
    .global = global_added,
    .global_remove = global_removed,
};

void vow_pw_graph_close(struct graph_watch *watch)
{
    if (!watch)
        return;
    watch->failed = true;
    struct program_node *program, *next;
    spa_list_for_each_safe(program, next, &watch->programs, link)
        release_program(program);
    if (watch->core_listening)
        spa_hook_remove(&watch->core_hook);
    if (watch->registry_listening)
        spa_hook_remove(&watch->registry_hook);
    if (watch->registry)
        api.proxy_destroy((struct pw_proxy *)watch->registry);
    if (watch->core)
        api.disconnect(watch->core);
    if (watch->context)
        api.context_destroy(watch->context);
    if (watch->loop) {
        pw_loop_leave(watch->loop);
        api.loop_destroy(watch->loop);
    }
    free(watch);
}

static void request_sync(struct graph_watch *watch)
{
    watch->synchronized = false;
    watch->sequence = pw_core_sync(watch->core, PW_ID_CORE, 0);
    if (watch->sequence < 0)
        watch->failed = true;
}

static int service_graph(struct graph_watch *watch)
{
    int result = pw_loop_iterate(watch->loop, 0);
    if (result < 0 && result != -EINTR)
        watch->failed = true;
    if (watch->bindings_pending && !watch->failed) {
        /* Extend the previous barrier once for all binds queued by this dispatch. */
        watch->bindings_pending = false;
        request_sync(watch);
    }
    return result;
}

/* Dispatch the request before the worker sleeps. Only the matching reply
 * releases the batch, even when new node binds supersede its sequence. */
int vow_pw_graph_checkpoint(struct graph_watch *watch)
{
    if (!watch || watch->failed || !watch->synchronized)
        return -1;
    request_sync(watch);
    if (!watch->failed)
        service_graph(watch);
    return watch->failed ? -1 : 0;
}

struct graph_watch *vow_pw_graph_open(uint32_t cookie, graph_event event, void *data)
{
    if (!cookie || !event || pthread_once(&initialized, load_api) != 0 || !available)
        return NULL;
    struct graph_watch *watch = calloc(1, sizeof(*watch));
    if (!watch)
        return NULL;
    spa_list_init(&watch->programs);
    watch->cookie = cookie;
    watch->event = event;
    watch->data = data;
    watch->loop = api.loop_new(NULL);
    if (!watch->loop)
        goto failed;
    pw_loop_enter(watch->loop);
    watch->context = api.context_new(watch->loop, NULL, 0);
    if (!watch->context)
        goto failed;
    watch->core = api.connect(watch->context, NULL, 0);
    if (!watch->core || pw_core_add_listener(watch->core, &watch->core_hook, &core_events, watch) < 0)
        goto failed;
    watch->core_listening = true;
    watch->registry = pw_core_get_registry(watch->core, PW_VERSION_REGISTRY, 0);
    if (!watch->registry ||
        pw_registry_add_listener(watch->registry, &watch->registry_hook, &registry_events, watch) < 0)
        goto failed;
    watch->registry_listening = true;
    watch->synchronized = true;
    if (vow_pw_graph_checkpoint(watch) == 0)
        return watch;
failed:
    vow_pw_graph_close(watch);
    return NULL;
}

/* Called on the owning worker before releasing PCM. Return 1 for a
 * same-server graph with a complete checkpoint, 0 while pending, -1 for
 * error. Bound each nonblocking dispatch so graph churn cannot starve audio. */
int vow_pw_graph_dispatch(struct graph_watch *watch)
{
    if (!watch || watch->failed)
        return -1;
    for (unsigned int i = 0; i < 8; ++i) {
        int result = service_graph(watch);
        if (watch->failed)
            return -1;
        if (result == 0)
            return watch->same_server && watch->synchronized;
    }
    return 0;
}
