// Talks to one of gfxstream's render threads the way its own `opengles` pipe does. That pipe lives in Google's emulator
// program rather than in the library, so guests that use the goldfish pipe need this in its place.
//
// The classes are gfxstream's, seen from outside: only what this needs, laid out the way the library has it.

#include <dlfcn.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>

#include <functional>
#include <memory>

namespace {

enum class State : int { Empty = 0, CanRead = 1, CanWrite = 2, Stopped = 4 };
enum class Result : int { Ok, TryAgain, Error };

// gfxstream::SmallFixedVector<char, 512>
struct Buffer {
    char *begin = room;
    char *end = room;
    size_t capacity = sizeof(room);
    char room[512];

    Buffer() {}
    Buffer(const Buffer &) = delete;
    ~Buffer() {
        if (begin != room) free(begin);
    }
    void resize(size_t size) {
        if (size > capacity) {
            if (begin != room) free(begin);
            begin = static_cast<char *>(malloc(size));
            capacity = size;
        }
        end = begin + size;
    }
};
static_assert(sizeof(Buffer) == 536);

struct Functions {
    void (*init)(void *frontend, std::shared_ptr<void> renderer, void *cookie, const void *features, void *fences);
    std::shared_ptr<void> (*create)(void *renderer, void *stream, uint32_t context);
    void (*process_started)(void *renderer, uint64_t id);
    void (*process_ended)(void *renderer, uint64_t id);
    void (*set_callback)(void *channel, std::function<void(State)> &&callback);
    void (*set_wanted)(void *channel, State events);
    State (*state)(const void *channel);
    Result (*write)(void *channel, Buffer &&buffer);
    Result (*read)(void *channel, Buffer *buffer);
    void (*stop)(void *channel);
};
Functions fn;
std::shared_ptr<void> renderer;

// The library makes its renderer, passes it on once, and never tells anyone.
void init(void *frontend, std::shared_ptr<void> r, void *cookie, const void *features, void *fences) {
    renderer = r;
    fn.init(frontend, std::move(r), cookie, features, fences);
}

struct Channel {
    std::shared_ptr<void> channel;
    // What the render thread sent and the guest has not taken yet.
    Buffer got;
    size_t taken = 0;

    bool fill() {
        if (taken < size_t(got.end - got.begin)) return true;
        taken = 0;
        got.end = got.begin;
        return fn.read(channel.get(), &got) == Result::Ok && got.end > got.begin;
    }
};

const int kAgain = -2, kIo = -4;

}  // namespace

extern "C" bool droidvm_replace_call(const void *inside, const char *symbol, void *replacement);

#define CHANNEL "_ZN9gfxstream4host17RenderChannelImpl"
#define RENDERER "_ZN9gfxstream4host12RendererImpl"
#define INIT \
    "_ZN9gfxstream4host17VirtioGpuFrontend4initENSt3__110shared_ptrINS_8RendererEEEPvRKNS0_10FeatureSetEPFvS6_P21stream_" \
    "renderer_fenceE"

// Finds the functions. Call before the library starts. False if this version of it lacks one.
extern "C" bool droidvm_channel_setup(void *library) {
    const struct {
        void **into;
        const char *name;
    } wanted[] = {
        {(void **)&fn.init, INIT},
        {(void **)&fn.create, RENDERER "19createRenderChannelEPNS_6StreamEj"},
        {(void **)&fn.process_started, RENDERER "28onGuestGraphicsProcessCreateEy"},
        {(void **)&fn.process_ended, RENDERER "20cleanupProcGLObjectsEy"},
        {(void **)&fn.set_callback,
         CHANNEL "16setEventCallbackEONSt3__18functionIFvNS_13RenderChannel5StateEEEE"},
        {(void **)&fn.set_wanted, CHANNEL "15setWantedEventsENS_13RenderChannel5StateE"},
        {(void **)&fn.state, "_ZNK9gfxstream4host17RenderChannelImpl5stateEv"},
        {(void **)&fn.write, CHANNEL "8tryWriteEONS_16SmallFixedVectorIcLm512EEE"},
        {(void **)&fn.read, CHANNEL "7tryReadEPNS_16SmallFixedVectorIcLm512EEE"},
        {(void **)&fn.stop, CHANNEL "4stopEv"},
    };
    for (const auto &w : wanted) {
        if (!(*w.into = dlsym(library, w.name))) return false;
    }
    return droidvm_replace_call((void *)fn.init, "_" INIT, (void *)init);
}

// A process of the guest starts to use the renderer, or ended and left things behind.
extern "C" void droidvm_process_started(uint64_t id) { fn.process_started(renderer.get(), id); }
extern "C" void droidvm_process_ended(uint64_t id) { fn.process_ended(renderer.get(), id); }

// Starts a render thread. `wake(context)` runs, with the channel locked, when something that was wanted happens;
// `drop(context)` when it no longer will.
extern "C" void *droidvm_channel_open(void (*wake)(void *), void (*drop)(void *), void *context) {
    std::shared_ptr<void> owner(context, drop);
    if (!renderer) return nullptr;
    auto channel = fn.create(renderer.get(), nullptr, 0);
    if (!channel) return nullptr;
    fn.set_callback(channel.get(), [wake, owner](State) { wake(owner.get()); });
    auto *c = new Channel;
    c->channel = std::move(channel);
    return c;
}

extern "C" void droidvm_channel_close(Channel *c) {
    fn.stop(c->channel.get());
    delete c;
}

extern "C" int droidvm_channel_state(Channel *c) {
    int state = int(fn.state(c->channel.get()));
    return c->taken < size_t(c->got.end - c->got.begin) ? state | int(State::CanRead) : state;
}

extern "C" void droidvm_channel_want(Channel *c, int events) { fn.set_wanted(c->channel.get(), State(events)); }

extern "C" int droidvm_channel_send(Channel *c, const iovec *from, int count) {
    size_t size = 0;
    for (int i = 0; i < count; i++) size += from[i].iov_len;
    Buffer buffer;
    buffer.resize(size);
    char *to = buffer.begin;
    for (int i = 0; i < count; to += from[i++].iov_len) memcpy(to, from[i].iov_base, from[i].iov_len);
    switch (fn.write(c->channel.get(), std::move(buffer))) {
        case Result::Ok: return int(size);
        case Result::TryAgain: return kAgain;
        default: return kIo;
    }
}

extern "C" int droidvm_channel_recv(Channel *c, const iovec *to, int count) {
    int total = 0;
    for (int i = 0; i < count; i++) {
        size_t filled = 0;
        while (filled < to[i].iov_len && c->fill()) {
            size_t left = c->got.end - c->got.begin - c->taken;
            size_t n = left < to[i].iov_len - filled ? left : to[i].iov_len - filled;
            memcpy(static_cast<char *>(to[i].iov_base) + filled, c->got.begin + c->taken, n);
            c->taken += n;
            filled += n;
        }
        total += int(filled);
        if (filled < to[i].iov_len) break;
    }
    if (total) return total;
    return int(fn.state(c->channel.get())) & int(State::Stopped) ? kIo : kAgain;
}
