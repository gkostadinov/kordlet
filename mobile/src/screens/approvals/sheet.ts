// The tier 3 approval sheet (BUILD_PLAN P10-05): the controller's own approval page opens in an in-app browser
// sheet (SFSafariViewController on iOS, a Custom Tab on Android), where the passkey signs exactly the payload the
// page shows. The app never sees the passkey or the decision: the decision reaches the inbox through the live
// stream, which resumes when the app is in front again (on Android the call below returns as soon as the tab opens).

import { Linking, Platform } from "react-native";
import * as WebBrowser from "expo-web-browser";

/** Opens the approval page at `url`; resolves when the owner closes the sheet (iOS) or once it is open (Android). */
export async function openApprovalSheet(url: string): Promise<void> {
  if (Platform.OS === "web") {
    await Linking.openURL(url);
    return;
  }
  await WebBrowser.openBrowserAsync(url, {
    presentationStyle: WebBrowser.WebBrowserPresentationStyle.PAGE_SHEET,
    dismissButtonStyle: "done",
    readerMode: false,
    enableBarCollapsing: false,
    showTitle: true,
  });
}
