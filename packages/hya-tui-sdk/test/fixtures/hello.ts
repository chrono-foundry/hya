import { defineTuiExtension } from "@hya/tui-sdk";

export default defineTuiExtension({
  activate(api) {
    console.log("activated");
    api.registerPanel({ id: "hello", title: "Hello", render: ({ context }) => `hello ${context.git?.branch ?? "?"}` });
  },
});
