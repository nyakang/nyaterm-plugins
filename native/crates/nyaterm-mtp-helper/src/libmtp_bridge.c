/* Keep libmtp ABI/layout details inside the independently shipped helper. */
#include <libmtp.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <stdint.h>

typedef int (*device_cb)(void *, const char *, const char *);
typedef int (*entry_cb)(void *, uint32_t, uint32_t, const char *, int, uint64_t, uint64_t);
void nya_mtp_init(void) { LIBMTP_Init(); LIBMTP_Set_Debug(0); }
static char *identity(LIBMTP_raw_device_t *raw, LIBMTP_mtpdevice_t *dev) {
    char *serial = LIBMTP_Get_Serialnumber(dev);
    if (!serial || !*serial || strlen(serial) > 2048) { free(serial); return NULL; }
    size_t size = strlen(serial) + 32;
    char *id = malloc(size);
    if (id) snprintf(id, size, "%04x:%04x:%s", raw->device_entry.vendor_id, raw->device_entry.product_id, serial);
    free(serial);
    return id;
}
int nya_mtp_discover(void *ctx, device_cb cb) {
    LIBMTP_raw_device_t *raw = NULL; int count = 0;
    int error = LIBMTP_Detect_Raw_Devices(&raw, &count);
    if (error == LIBMTP_ERROR_NO_DEVICE_ATTACHED) return 0;
    if (error || count < 0 || count > 256) { free(raw); return -1; }
    int result = 0;
    for (int i = 0; i < count; i++) {
        LIBMTP_mtpdevice_t *dev = LIBMTP_Open_Raw_Device_Uncached(&raw[i]);
        if (!dev) { result = -1; continue; }
        char *id = identity(&raw[i], dev);
        char *name = LIBMTP_Get_Friendlyname(dev);
        if (id && cb(ctx, id, name ? name : "Android MTP")) result = -1;
        free(id); free(name); LIBMTP_Release_Device(dev);
    }
    free(raw); return result;
}
void *nya_mtp_open(const char *wanted) {
    LIBMTP_raw_device_t *raw = NULL; int count = 0;
    if (LIBMTP_Detect_Raw_Devices(&raw, &count) || count < 0 || count > 256) { free(raw); return NULL; }
    LIBMTP_mtpdevice_t *found = NULL;
    for (int i = 0; i < count; i++) {
        LIBMTP_mtpdevice_t *dev = LIBMTP_Open_Raw_Device_Uncached(&raw[i]);
        if (!dev) continue;
        char *id = identity(&raw[i], dev);
        int match = id && !strcmp(id, wanted); free(id);
        if (match) {
            /* Duplicate serials must not select an arbitrary device. */
            if (found) { LIBMTP_Release_Device(found); LIBMTP_Release_Device(dev); found = NULL; break; }
            found = dev;
        } else LIBMTP_Release_Device(dev);
    }
    free(raw); return found;
}
void nya_mtp_close(void *dev) { if (dev) LIBMTP_Release_Device(dev); }
static int emit(void *ctx, entry_cb cb, LIBMTP_file_t *file) {
    return cb(ctx, file->storage_id, file->item_id, file->filename ? file->filename : "", file->filetype == LIBMTP_FILETYPE_FOLDER, file->filesize, file->modificationdate > 0 ? (uint64_t)file->modificationdate : 0);
}
int nya_mtp_list(void *device, uint32_t storage, uint32_t parent, void *ctx, entry_cb cb) {
    LIBMTP_mtpdevice_t *dev = device;
    if (!dev) return -1;
    LIBMTP_Clear_Errorstack(dev);
    if (!storage) {
        if (LIBMTP_Get_Storage(dev, 0)) return -1;
        int count = 0;
        for (LIBMTP_devicestorage_t *s = dev->storage; s; s = s->next) {
            if (++count > 256 || cb(ctx, s->id, 0, s->StorageDescription ? s->StorageDescription : "Storage", 1, 0, 0)) return -1;
        }
        return count ? 0 : -1;
    }
    uint32_t *children = NULL;
    int count = LIBMTP_Get_Children(dev, storage, parent ? parent : LIBMTP_FILES_AND_FOLDERS_ROOT, &children);
    if (count < 0 || count > 100000) { free(children); return -1; }
    int result = 0;
    for (int i = 0; i < count; i++) {
        LIBMTP_file_t *f = LIBMTP_Get_Filemetadata(dev, children[i]);
        if (!f) { result = -1; break; }
        if (f->storage_id != storage || emit(ctx, cb, f)) result = -1;
        LIBMTP_destroy_file_t(f);
        if (result) break;
    }
    free(children); return result;
}
int nya_mtp_stat(void *dev, uint32_t storage, uint32_t object, void *ctx, entry_cb cb) {
    if (!dev || !object) return -1;
    LIBMTP_file_t *f = LIBMTP_Get_Filemetadata(dev, object);
    if (!f) return -1;
    int result = f->storage_id != storage ? -1 : emit(ctx, cb, f);
    LIBMTP_destroy_file_t(f); return result;
}
int nya_mtp_mkdir(void *dev, uint32_t storage, uint32_t parent, const char *name, void *ctx, entry_cb cb) {
    uint32_t id = LIBMTP_Create_Folder(dev, (char *)name, parent, storage);
    return id ? nya_mtp_stat(dev, storage, id, ctx, cb) : -1;
}
int nya_mtp_download(void *dev, uint32_t object, void *ctx, MTPDataPutFunc cb) {
    return LIBMTP_Get_File_To_Handler(dev, object, cb, ctx, NULL, NULL);
}
int nya_mtp_upload(void *dev, uint32_t storage, uint32_t parent, const char *name, uint64_t size, void *ctx, MTPDataGetFunc cb, void *entries, entry_cb emit_entry) {
    LIBMTP_file_t *file = LIBMTP_new_file_t();
    if (!file) return -1;
    file->storage_id = storage; file->parent_id = parent; file->filename = strdup(name);
    file->filesize = size; file->filetype = LIBMTP_FILETYPE_UNKNOWN;
    int result = file->filename ? LIBMTP_Send_File_From_Handler(dev, cb, ctx, file, NULL, NULL) : -1;
    if (!result) result = emit(entries, emit_entry, file);
    /* Only the exact newly created handle may be cleaned up on failure. */
    else if (file->item_id) LIBMTP_Delete_Object(dev, file->item_id);
    LIBMTP_destroy_file_t(file); return result;
}
