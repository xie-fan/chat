import type { ConversationView, FriendView, RequestsView } from "../types";
import { createStore } from "./createStore";

export interface ContactsState {
  friends: FriendView[];
  friendsLoaded?: boolean;
  requests: RequestsView;
}

const initialContactsState = (): ContactsState => ({
  friends: [],
  friendsLoaded: false,
  requests: { incoming: [], outgoing: [] },
});

export const contactsStore = createStore<ContactsState>(initialContactsState);

export const useContactsStore = contactsStore.useStore;

export function isReadonlyDm(
  conv: ConversationView,
  s: Pick<ContactsState, "friends" | "friendsLoaded">,
): boolean {
  return (
    conv.kind === "dm" &&
    !!conv.peer &&
    s.friendsLoaded === true &&
    !s.friends.some((f) => f.user.id === conv.peer!.id)
  );
}
