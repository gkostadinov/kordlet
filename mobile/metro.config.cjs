// Metro configuration (BUILD_PLAN P10-05): the Expo defaults, plus the web client's shared core
// (`../web/core` and `../web/src/transcript/model.js`), which the app imports so web and mobile apply the same
// patches, transcripts and rules. The package is an ES module, so this file is CommonJS by its extension.
const path = require("path");
const { getDefaultConfig } = require("expo/metro-config");

const config = getDefaultConfig(__dirname);
config.watchFolders = [...(config.watchFolders ?? []), path.resolve(__dirname, "../web/core"), path.resolve(__dirname, "../web/src/transcript")];

module.exports = config;
