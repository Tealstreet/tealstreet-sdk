// A package the web app's view code imports and the policy never calls (an unbuilt dist): any member is inert.
const inert = new Proxy(function inert() {}, {
  get: (_t, key) => (key === '__esModule' ? false : key === Symbol.toPrimitive ? () => '' : inert),
  apply: () => inert,
  construct: () => inert,
});
module.exports = inert;
