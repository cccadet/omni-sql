/* global require, process, module, __dirname */
/* eslint-disable @typescript-eslint/no-require-imports -- a .node addon can only be loaded with require */
"use strict";
// Loads the platform build produced by build.mjs (cargo + napi-rs).
const path = require("node:path");

const file = `omni-sql-flight.${process.platform}-${process.arch}.node`;
module.exports = require(path.join(__dirname, file));
