import openapiTS, { astToString } from 'openapi-typescript';
import { generateApi } from '../../web-shared/gen-api.mjs';

await generateApi(import.meta.url, openapiTS, astToString);
