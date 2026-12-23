/* Run against Ubuntu's matching FreeRDP 3 headers, without a running desktop.
 * cc -Wall -Wextra -Werror test_wpldisplay.c $(pkg-config --cflags freerdp3) -lsystemd */
#include <assert.h>
#include "../../src/controller/hyperv/wpldisplay.c"

static UINT16 sound = 1004, control = 1005;
static unsigned sent;
static BOOL send_ok = TRUE;

UINT16 freerdp_channels_get_id_by_name(freerdp *client, const char *channel) {
    (void)client;
    if (!strcmp(channel, RDPSND_CHANNEL_NAME))
        return sound;
    assert(!strcmp(channel, DRDYNVC_SVC_CHANNEL_NAME));
    return control;
}

static BOOL send_data(freerdp *client, UINT16 channel, const BYTE *bytes, size_t size) {
    (void)client;
    /* DYNVC_CREATE_RSP for channel 0x1234, HRESULT E_NOTIMPL. */
    const BYTE expected[] = {0x11, 0x34, 0x12, 0x01, 0x40, 0x00, 0x80};
    assert(channel == 1005 && size == sizeof(expected));
    assert(!memcmp(bytes, expected, size));
    ++sent;
    return send_ok;
}

static BOOL check_plugin(proxyPluginsManager *manager, const proxyPlugin *plugin) {
    (void)manager;
    freerdp client = {.SendChannelData = send_data};
    rdpContext ctx = {.instance = &client};
    proxyData data = {.pc = &ctx};
    proxyChannelDataEventInfo event = {.channel_id = 0x1234};
    proxyFilterFn filter = plugin->DynamicChannelCreate;
    assert(filter && plugin->ClientRedirect);
    event.channel_name = "Microsoft::Windows::RDS::Graphics";
    assert(filter(NULL, &data, &event));
    event.channel_name = RDPSND_DVC_CHANNEL_NAME;
    sound = UINT16_MAX;
    assert(filter(NULL, &data, &event));
    sound = 1004;
    control = 0;
    assert(filter(NULL, &data, &event));
    assert(sent == 0);
    control = 1005;
    send_ok = FALSE;
    assert(filter(NULL, &data, &event));
    send_ok = TRUE;
    assert(!filter(NULL, &data, &event));
    assert(sent == 2);
    return TRUE;
}

int main(void) {
    proxyPluginsManager manager = {.RegisterPlugin = check_plugin};
    return proxy_module_entry_point(&manager, NULL) ? 0 : 1;
}
