/* Ubuntu GNOME Remote Login to Hyper-V Enhanced Session.
 * FreeRDP 3 proxy module. GDM transfers a broker connection first to a
 * greeter, then to the authenticated Wayland user. Tell the Hyper-V
 * display client only after that second handover. The notification has
 * no credentials or reconnect state. It does not log in a user. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <systemd/sd-login.h>
#include <freerdp/freerdp.h>
#include <freerdp/session.h>
#include <freerdp/update.h>
#include <freerdp/server/proxy/proxy_context.h>
#include <freerdp/server/proxy/proxy_modules_api.h>

static const char name[] = "wpldisplay";
static int greeter_seen;
static int desktop_seen;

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
        .description = "Notify VMConnect of the GNOME session handover",
        .ClientRedirect = on_redirect
    };
    return mgr->RegisterPlugin(mgr, &plugin);
}
