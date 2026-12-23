/* Ubuntu GNOME Remote Login to Hyper-V Enhanced Session.
 * FreeRDP 3 proxy module. GDM transfers a broker connection first to a
 * greeter, then to the authenticated Wayland user. Tell the Hyper-V
 * display client only after that second handover. The notification has
 * no credentials or reconnect state. It does not log in a user. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <systemd/sd-login.h>
#include <freerdp/channels/channels.h>
#include <freerdp/channels/drdynvc.h>
#include <freerdp/channels/rdpsnd.h>
#include <freerdp/freerdp.h>
#include <freerdp/session.h>
#include <freerdp/update.h>
#include <freerdp/server/proxy/proxy_context.h>
#include <freerdp/server/proxy/proxy_modules_api.h>
#include <winpr/endian.h>
#include <winpr/error.h>

static const char name[] = "wpldisplay";
static int greeter_seen;
static int desktop_seen;

/* GNOME sends the audio formats immediately after DVC CREATE. The FreeRDP
 * proxy drops that packet while waiting for VMConnect's CREATE response.
 * When the client negotiated rdpsnd, explicitly decline just the playback
 * DVC so GNOME retries on that static channel. A filter alone leaves GNOME
 * waiting for a reply until the audio handshake times out. */
static BOOL on_dynamic_channel(proxyPlugin *plugin, proxyData *data, void *context) {
    (void)plugin;
    const proxyChannelDataEventInfo *event = context;
    if (!event || !event->channel_name || strcmp(event->channel_name, RDPSND_DVC_CHANNEL_NAME))
        return TRUE;
    freerdp *client = data->pc ? data->pc->instance : NULL;
    if (!client || !client->SendChannelData)
        return TRUE;
    UINT16 sound = freerdp_channels_get_id_by_name(client, RDPSND_CHANNEL_NAME);
    UINT16 control = freerdp_channels_get_id_by_name(client, DRDYNVC_SVC_CHANNEL_NAME);
    if (!sound || sound == UINT16_MAX || !control || control == UINT16_MAX)
        return TRUE;

    /* MS-RDPEDYC 2.2.2.2, CREATE response with a two-byte channel id. */
    BYTE reply[7] = {0x11};
    winpr_Data_Write_UINT16(reply + 1, event->channel_id);
    winpr_Data_Write_UINT32(reply + 3, (UINT32)E_NOTIMPL);
    if (!client->SendChannelData(client, control, reply, sizeof(reply)))
        return TRUE;
    fputs("wpldisplay: requested static rdpsnd playback\n", stderr);
    return FALSE;
}

static int remote_desktop_active(void) {
    char **ids = NULL;
    int found = 0;
    int n = sd_get_sessions(&ids);
    for (int i = 0; i < n; ++i) {
        char *type = NULL, *cls = NULL, *service = NULL;
        if (!found && sd_session_is_remote(ids[i]) > 0 &&
            sd_session_is_active(ids[i]) > 0 &&
            sd_session_get_type(ids[i], &type) >= 0 && !strcmp(type, "wayland") &&
            sd_session_get_class(ids[i], &cls) >= 0 && !strcmp(cls, "user") &&
            sd_session_get_service(ids[i], &service) >= 0 && !strncmp(service, "gdm-", 4))
            found = 1;
        free(type);
        free(cls);
        free(service);
        free(ids[i]);
    }
    free(ids);
    return found;
}

static BOOL on_redirect(proxyPlugin *plugin, proxyData *data, void *context) {
    (void)context;
    proxyPluginsManager *mgr = plugin->mgr;
    void *state = mgr->GetPluginData(mgr, name, data);
    if (!state) {
        if (mgr->SetPluginData(mgr, name, data, &greeter_seen))
            fputs("wpldisplay: GDM greeter handover\n", stderr);
        return TRUE;
    }
    if (state == &greeter_seen && remote_desktop_active()) {
        rdpContext *peer = data->ps;
        if (peer && peer->update && peer->update->SaveSessionInfo &&
            mgr->SetPluginData(mgr, name, data, &desktop_seen)) {
            BOOL sent = peer->update->SaveSessionInfo(peer, INFO_TYPE_LOGON_PLAIN_NOTIFY, NULL);
            fprintf(stderr,"wpldisplay: GNOME desktop handover, logon notify %s\n",sent ? "sent" : "unavailable");
        }
    } else if (state == &greeter_seen) {
        fputs("wpldisplay: user desktop not yet active\n", stderr);
    }
    return TRUE;
}

BOOL proxy_module_entry_point(proxyPluginsManager *mgr, void *unused) {
    (void)unused;
    const proxyPlugin plugin = {
        .name = name,
        .description = "GNOME session handover and audio playback for VMConnect",
        .DynamicChannelCreate = on_dynamic_channel,
        .ClientRedirect = on_redirect
    };
    return mgr->RegisterPlugin(mgr, &plugin);
}
