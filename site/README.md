# 产品主页与文档网站

首页介绍桌面客户端、两种公网连接和统一 VPS 部署。文档中心从 Git 跟踪的 docs/ Markdown 生成，按主题组织，支持搜索标题和小节。文中的源码链接指向对应仓库，Mermaid 图表使用随站分发的渲染器。服务器示例从 tools/internet/server.example.yaml 取得。

## 本地构建

需要 Python 3.11 或更新版本。以下命令从仓库根目录运行。

~~~sh
python3 -m venv /tmp/eclipse-pages-env
/tmp/eclipse-pages-env/bin/python -m pip install -r site/requirements.txt
/tmp/eclipse-pages-env/bin/python site/build.py
python3 -m http.server 8000 --directory dist/pages
~~~

构建会核对页面、锚点和静态资源。离线环境可用 --mermaid-archive 传入构建脚本指定版本的 Mermaid npm 原始归档，校验使用同一个 SHA-512。构建目录为 dist/pages/。新增图片需要先核对公开内容，再加入构建脚本的图片白名单。

## GitHub Pages

仓库管理员在 Settings → Pages → Build and deployment → Source 选择 **GitHub Actions**。将站点或文档改动推送至 master 后，Product website 工作流会构建并部署；也可以在 Actions → Product website → Run workflow 手动选择 master。仓库拉取请求只执行构建与校验。部署完成后，从 github-pages 环境进入实际站点。

页面和资源使用相对链接，能够部署在项目子路径。工作流只上传 dist/pages/。
