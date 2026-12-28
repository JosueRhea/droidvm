// Works around lost drawing in ANGLE's Metal backend.
//
// A texture made with glTexImage2D gets its final Metal texture when it is first sampled. A framebuffer that already
// draws into it keeps drawing into the old one, and what it draws from then on is lost. SurfaceFlinger does exactly
// that whenever it blurs: it draws the wallpaper into a new buffer, samples it, and goes on drawing. Buffers on
// screen are reused, so they show it for a frame at most, but every screenshot is taken into a new one.
//
// glTexStorage2D gives a texture its final form right away. gfxstream looks its GL functions up with dlsym, so that is
// where this steps in. It only changes the buffers gfxstream makes for the guest, never the guest's own textures,
// which it may well define again.

#include <dlfcn.h>
#include <mach-o/dyld.h>
#include <mach-o/loader.h>
#include <mach-o/nlist.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#define GL_TEXTURE_2D 0x0DE1
#define GL_RGBA8 0x8058
#define GL_RGBA 0x1908
#define GL_UNSIGNED_BYTE 0x1401

typedef void (*TexImage2D)(unsigned, int, int, int, int, int, unsigned, unsigned, const void *);
typedef void (*TexStorage2D)(unsigned, int, unsigned, int, int);
typedef void *(*GetProcAddress)(const char *);

static TexImage2D tex_image;
static TexStorage2D tex_storage;
static GetProcAddress get_proc_address;
static _Thread_local bool making_buffer;

void droidvm_making_buffer(bool on) { making_buffer = on; }

static void image(unsigned target, int level, int internal, int w, int h, int border, unsigned format, unsigned type,
                  const void *data) {
    if (making_buffer && !data && target == GL_TEXTURE_2D && level == 0 && internal == GL_RGBA8 && format == GL_RGBA &&
        type == GL_UNSIGNED_BYTE) {
        tex_storage(target, 1, GL_RGBA8, w, h);
    } else {
        tex_image(target, level, internal, w, h, border, format, type, data);
    }
}

static void *wrap(const char *name, void *found);

static void *proc_address(const char *name) { return wrap(name, get_proc_address(name)); }

static void *wrap(const char *name, void *found) {
    bool image_call = strcmp(name, "glTexImage2D") == 0;
    Dl_info lib;
    if (!found || !(image_call || strcmp(name, "eglGetProcAddress") == 0)) return found;
    // gfxstream's own functions of these names, which call ANGLE's, stay as they are.
    if (!dladdr(found, &lib) || !strstr(lib.dli_fname, "gles_angle")) return found;
    if (!image_call) {
        get_proc_address = (GetProcAddress)found;
        return (void *)proc_address;
    }
    void *angle = dlopen(lib.dli_fname, RTLD_NOW | RTLD_NOLOAD);
    TexStorage2D storage = angle ? (TexStorage2D)dlsym(angle, "glTexStorage2D") : NULL;
    if (!storage) return found;
    tex_image = (TexImage2D)found;
    tex_storage = storage;
    return (void *)image;
}

static void *lookup(void *lib, const char *name) {
    void *found = dlsym(lib, name);
    return name ? wrap(name, found) : found;
}

// Makes the library that contains `inside` call `replacement` instead of `symbol`. Returns false if it never calls that,
// or not the way this expects.
bool droidvm_replace_call(const void *inside, const char *symbol, void *replacement) {
    Dl_info info;
    if (!dladdr(inside, &info)) return false;
    const struct mach_header_64 *mh = info.dli_fbase;
    const struct symtab_command *symtab = NULL;
    const struct dysymtab_command *dysymtab = NULL;
    const struct section_64 *pointers = NULL;
    uintptr_t slide = 0, linkedit = 0;
    const struct load_command *lc = (const void *)(mh + 1);
    for (uint32_t i = 0; i < mh->ncmds; i++, lc = (const void *)((const char *)lc + lc->cmdsize)) {
        if (lc->cmd == LC_SYMTAB) symtab = (const void *)lc;
        if (lc->cmd == LC_DYSYMTAB) dysymtab = (const void *)lc;
        if (lc->cmd != LC_SEGMENT_64) continue;
        const struct segment_command_64 *seg = (const void *)lc;
        if (strcmp(seg->segname, SEG_TEXT) == 0) slide = (uintptr_t)mh - seg->vmaddr;
        if (strcmp(seg->segname, SEG_LINKEDIT) == 0) linkedit = seg->vmaddr - seg->fileoff;
        const struct section_64 *sect = (const void *)(seg + 1);
        for (uint32_t j = 0; j < seg->nsects; j++) {
            if ((sect[j].flags & SECTION_TYPE) == S_LAZY_SYMBOL_POINTERS) pointers = &sect[j];
        }
    }
    if (!symtab || !dysymtab || !pointers || !linkedit) return false;
    linkedit += slide;
    const struct nlist_64 *symbols = (const void *)(linkedit + symtab->symoff);
    const char *names = (const char *)(linkedit + symtab->stroff);
    const uint32_t *indirect = (const uint32_t *)(linkedit + dysymtab->indirectsymoff) + pointers->reserved1;
    void **slots = (void **)(pointers->addr + slide);
    for (size_t i = 0; i < pointers->size / sizeof(void *); i++) {
        if (indirect[i] >= symtab->nsyms) continue; // absolute or local
        if (strcmp(names + symbols[indirect[i]].n_un.n_strx, symbol) == 0) {
            slots[i] = replacement;
            return true;
        }
    }
    return false;
}

// Makes the library that contains `inside` use `lookup` for dlsym. Returns false if that does not work.
bool droidvm_fix_buffer_storage(const void *inside) { return droidvm_replace_call(inside, "_dlsym", (void *)lookup); }
