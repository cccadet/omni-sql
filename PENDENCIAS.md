# Pendências para as próximas versões

## Microsoft Store: trocar o "em breve" pelo link

Os três README, o site (inglês e português), `docs/INSTALL.md`, `docs/README.md` e
`apps/docs/content/index.mdx` dizem que a versão da Store sai em breve. Quando ela
for publicada, colocar a Store como download principal do Windows, com o link
`https://apps.microsoft.com/detail/9PF4NQLD6DF6`. Os textos prontos estão no commit
`fd67a15`.

## Microsoft Store: página em chinês

O app tem a interface em chinês e o pacote declara `zh-CN`, mas a página da Store
só existe em inglês e português. No envio da 1.0.0, a página em chinês foi
removida porque estava vazia e impedia o envio.

Para fazer, no envio da próxima versão estável:

1. Traduzir para o chinês simplificado os textos da página: descrição curta,
   descrição, recursos, legendas das imagens e termos de busca. Guardar junto dos
   textos em inglês e português.
2. No Partner Center, em Listagens da Store → Adicionar/remover idiomas, escolher
   "Adicionar" em Chinês (China).
3. Preencher a página com os textos e as mesmas cinco imagens.
