#include <limits.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

#include "lauxlib.h"
#include "lua.h"
#include "lualib.h"

#define IMPORT(name) __attribute__((import_module("vera:sim@1.0"), import_name(name)))
IMPORT("frame") uint32_t game_frame(void);
IMPORT("log") void game_log(const char *, size_t);
IMPORT("random") int game_random(int32_t, int32_t, int32_t *);
IMPORT("lookup") int game_lookup(int32_t, const char *, size_t, int32_t *);
IMPORT("get") int game_get(int64_t, int32_t, int64_t *);
IMPORT("set") int game_set(int64_t, int32_t, int64_t);
IMPORT("var_get") int game_var_get(int64_t, int32_t, int64_t *);
IMPORT("var_set") int game_var_set(int64_t, int32_t, int64_t);

/* Matches wasm-ext/src/lib.rs ActionParams. */
typedef struct {
    int32_t id, arg, arg2;
    int64_t value, value2, cell, house, other;
    const char *text;
    int32_t text_len;
    int32_t extra, extra_len;
} ActionParams;
_Static_assert(sizeof(ActionParams) == 72, "VERA ActionParams layout");
_Static_assert(offsetof(ActionParams, text) == 56, "VERA ActionParams text");
IMPORT("action") int game_action(int32_t, int64_t, const ActionParams *, size_t, int64_t *);

/* libc can reference stream functions even for its in-memory formatting
 * paths. Resolve those references in the guest. No WASI imports are provided
 * by the game, and a Lua script cannot open a file or use a host descriptor. */
enum { WASI_BADF = 8 };
int __imported_wasi_snapshot_preview1_fd_close(int fd) { return WASI_BADF; }
int __imported_wasi_snapshot_preview1_fd_prestat_get(int fd, void *out) { return WASI_BADF; }
int __imported_wasi_snapshot_preview1_fd_prestat_dir_name(int fd, char *path, size_t length) { return WASI_BADF; }
int __imported_wasi_snapshot_preview1_fd_read(int fd, const void *vec, size_t count, size_t *read) { return WASI_BADF; }
int __imported_wasi_snapshot_preview1_fd_seek(int fd, int64_t offset, int whence, uint64_t *out) { return WASI_BADF; }
int __imported_wasi_snapshot_preview1_fd_write(int fd, const void *vec, size_t count, size_t *written) { return WASI_BADF; }
_Noreturn void __imported_wasi_snapshot_preview1_proc_exit(int status) { __builtin_trap(); }

/* The game replaces this region of the module's initial data with the Lua
 * source. Length is volatile because the linked template starts empty. */
enum { MAX_SOURCE = 65536 };
static const struct {
    char marker[24];
    volatile uint32_t length;
    char source[MAX_SOURCE];
} script = {
    .marker = "VERA20K_LUA_SOURCE_V1!!",
    .length = 0,
    .source = { [0 ... MAX_SOURCE - 1] = '\x5a' },
};

static lua_State *state;

_Noreturn void vera_lua_fault(lua_State *L, int status) {
    if (status != LUA_ERRMEM && lua_type(L, -1) == LUA_TSTRING) {
        size_t length;
        const char *message = lua_tolstring(L, -1, &length);
        game_log(message, length > 240 ? 240 : length);
    } else {
        static const char message[] = "rules.lua stopped with a Lua error";
        game_log(message, sizeof(message) - 1);
    }
    __builtin_trap();
}

static int32_t integer32(lua_State *L, int index) {
    lua_Integer value = luaL_checkinteger(L, index);
    luaL_argcheck(L, value >= INT32_MIN && value <= INT32_MAX, index, "expected a 32-bit integer");
    return (int32_t)value;
}

static int32_t name_id(lua_State *L, int32_t kind, int index) {
    size_t length;
    const char *name = luaL_checklstring(L, index, &length);
    int32_t id;
    if (game_lookup(kind, name, length, &id) != 0) {
        luaL_argerror(L, index, "unknown name in the game's rules");
    }
    return id;
}

static int value_and_status(lua_State *L, int64_t value, int status) {
    if (status == 0) lua_pushinteger(L, value);
    else lua_pushnil(L);
    lua_pushinteger(L, status);
    return 2;
}

static int frame(lua_State *L) {
    lua_pushinteger(L, game_frame());
    return 1;
}

static int log_line(lua_State *L) {
    size_t length;
    const char *line = luaL_checklstring(L, 1, &length);
    game_log(line, length);
    return 0;
}

static int random_integer(lua_State *L) {
    int32_t low = integer32(L, 1);
    int32_t high = integer32(L, 2);
    int32_t value = 0;
    int status = game_random(low, high, &value);
    return value_and_status(L, value, status);
}

static int get_property(lua_State *L) {
    int64_t target = luaL_checkinteger(L, 1);
    int32_t property = name_id(L, 19, 2);
    int64_t value = 0;
    int status = game_get(target, property, &value);
    return value_and_status(L, value, status);
}

static int set_property(lua_State *L) {
    int status = game_set(luaL_checkinteger(L, 1), name_id(L, 19, 2), luaL_checkinteger(L, 3));
    lua_pushinteger(L, status);
    return 1;
}

static int get_variable(lua_State *L) {
    int64_t value = 0;
    int status = game_var_get(luaL_checkinteger(L, 1), integer32(L, 2), &value);
    return value_and_status(L, value, status);
}

static int set_variable(lua_State *L) {
    int status = game_var_set(luaL_checkinteger(L, 1), integer32(L, 2), luaL_checkinteger(L, 3));
    lua_pushinteger(L, status);
    return 1;
}

static int64_t field(lua_State *L, const char *key, int64_t fallback, int check32) {
    lua_getfield(L, 3, key);
    int64_t value = fallback;
    if (!lua_isnil(L, -1)) value = check32 ? integer32(L, lua_gettop(L)) : luaL_checkinteger(L, -1);
    lua_pop(L, 1);
    return value;
}

static int action(lua_State *L) {
    int kind = name_id(L, 21, 1);
    int64_t target = luaL_optinteger(L, 2, 0);
    ActionParams params = { .id = -1 };
    if (!lua_isnoneornil(L, 3)) {
        luaL_checktype(L, 3, LUA_TTABLE);
        params.id = (int32_t)field(L, "id", -1, 1);
        params.arg = (int32_t)field(L, "arg", 0, 1);
        params.arg2 = (int32_t)field(L, "arg2", 0, 1);
        params.value = field(L, "value", 0, 0);
        params.value2 = field(L, "value2", 0, 0);
        params.cell = field(L, "cell", 0, 0);
        params.house = field(L, "house", 0, 0);
        params.other = field(L, "other", 0, 0);
        lua_getfield(L, 3, "text");
        if (!lua_isnil(L, -1)) {
            size_t length;
            params.text = luaL_checklstring(L, -1, &length);
            params.text_len = (int32_t)length;
        }
    }
    int64_t result = 0;
    int status = game_action(kind, target, &params, sizeof(params), &result);
    return value_and_status(L, result, status);
}

#include "model_frame.h"
#include "simulation.h"
#include "api.inc"

static void *allocate(void *unused, void *ptr, size_t old_size, size_t size) {
    (void)unused;
    (void)old_size;
    if (size != 0) return realloc(ptr, size);
    free(ptr);
    return NULL;
}

static void open_library(const char *name, lua_CFunction open) {
    luaL_requiref(state, name, open, 1);
    lua_pop(state, 1);
}

__attribute__((export_name("vera_init")))
void init(void) {
    uint32_t length = script.length;
    if (length == 0 || length > MAX_SOURCE) __builtin_trap();
    state = lua_newstate(allocate, NULL);
    if (state == NULL) __builtin_trap();
    open_library(LUA_GNAME, luaopen_base);
    open_library(LUA_TABLIBNAME, luaopen_table);
    open_library(LUA_STRLIBNAME, luaopen_string);
    open_library(LUA_UTF8LIBNAME, luaopen_utf8);
    static const luaL_Reg api[] = {
        {"_query",query}, {"_has",supported}, {"_on",subscribe}, {"_off",unsubscribe},
        {"try_lookup",try_lookup}, {"name_of",name_of}, {"get_many",get_many},
        {"modify",modify}, {"unmodify",unmodify},
        {"release_effect",release_effect}, {"model_frame",model_frame},{"draw_model_frame",draw_model_frame},
        {"frame", frame}, {"log", log_line}, {"random", random_integer},
        {"lookup", lookup}, {"get", get_property}, {"set", set_property},
        {"var_get", get_variable}, {"var_set", set_variable}, {"action", action},
        {NULL, NULL},
    };
    luaL_newlib(state, api);
    lua_setglobal(state, "vera");
    int status = luaL_loadbufferx(state, api_source, sizeof(api_source)-1, "@api.lua", "t");
    if (status != LUA_OK) vera_lua_fault(state, status);
    lua_call(state, 0, 2);
    lua_setfield(state, LUA_REGISTRYINDEX, "oreo_dispatch");
    lua_setfield(state, LUA_REGISTRYINDEX, "oreo_areas");
    status = luaL_loadbufferx(state, script.source, length, "@rules.lua", "t");
    if (status != LUA_OK) vera_lua_fault(state, status);
    lua_call(state, 0, 0);
}

static void callback(const char *name) {
    int type = lua_getglobal(state, name);
    if (type == LUA_TNIL) {
        lua_pop(state, 1);
        return;
    }
    lua_pushinteger(state, game_frame());
    lua_call(state, 1, 0);
}

__attribute__((export_name("on_scenario_start")))
void on_start(void) { callback("on_start"); }

__attribute__((export_name("on_frame")))
void on_frame(void) {
    lua_getfield(state, LUA_REGISTRYINDEX, "oreo_areas");
    lua_pushinteger(state, game_frame());
    lua_call(state, 1, 0);
    callback("on_frame");
}
